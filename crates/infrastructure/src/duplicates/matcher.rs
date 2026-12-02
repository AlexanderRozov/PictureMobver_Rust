use picturemobver_core::duplicates::{
    hamming_distance, DuplicateFileRecord, DuplicateGroup, DuplicateGroupKind,
};
use std::collections::{HashMap, HashSet};

/// Deterministic perceptual matcher. A BK-tree narrows candidate representatives by
/// pHash Hamming distance; dHash is then used as a second independent filter.
pub struct DuplicateMatcher;

impl DuplicateMatcher {
    pub fn find_exact_groups(files: &[DuplicateFileRecord]) -> Vec<DuplicateGroup> {
        let mut by_hash: HashMap<&str, Vec<&DuplicateFileRecord>> = HashMap::new();
        for file in files {
            by_hash.entry(file.sha256.as_str()).or_default().push(file);
        }
        let mut groups: Vec<DuplicateGroup> = by_hash
            .into_values()
            .filter(|group| group.len() > 1)
            .map(|mut group| {
                group.sort_by_key(|file| file.full_path.to_string_lossy().to_ascii_lowercase());
                DuplicateGroup {
                    kind: DuplicateGroupKind::Exact,
                    files: group.into_iter().cloned().collect(),
                    maximum_p_hash_distance: None,
                    maximum_d_hash_distance: None,
                }
            })
            .collect();
        groups.sort_by_key(|group| std::cmp::Reverse(group.files.len()));
        groups
    }

    pub fn find_visual_groups(
        files: &[DuplicateFileRecord],
        p_hash_threshold: u32,
        d_hash_threshold: u32,
    ) -> Result<Vec<DuplicateGroup>, String> {
        if p_hash_threshold > 64 || d_hash_threshold > 64 {
            return Err("Hash thresholds must be between 0 and 64.".into());
        }

        let exact_paths: HashSet<String> = Self::find_exact_groups(files)
            .into_iter()
            .flat_map(|group| group.files)
            .map(|file| file.full_path.to_string_lossy().to_ascii_lowercase())
            .collect();

        let mut candidates: Vec<&DuplicateFileRecord> = files
            .iter()
            .filter(|file| {
                !exact_paths.contains(&file.full_path.to_string_lossy().to_ascii_lowercase())
                    && !file.is_animated
                    && file.p_hash.is_some()
                    && file.d_hash.is_some()
            })
            .collect();
        candidates.sort_by_key(|file| file.full_path.to_string_lossy().to_ascii_lowercase());

        let mut groups: Vec<Vec<DuplicateFileRecord>> = Vec::new();
        let mut representatives = BkTree::default();

        for candidate in candidates {
            let candidate_p = candidate.p_hash.unwrap();
            let candidate_d = candidate.d_hash.unwrap();
            let mut best_group: Option<usize> = None;
            let mut best_score = u32::MAX;

            for group_index in representatives.find(candidate_p, p_hash_threshold) {
                let group = &groups[group_index];
                let representative = &group[0];
                let p_distance = hamming_distance(candidate_p, representative.p_hash.unwrap());
                let d_distance = hamming_distance(candidate_d, representative.d_hash.unwrap());
                if d_distance > d_hash_threshold {
                    continue;
                }
                let score = p_distance + d_distance;
                if score < best_score {
                    best_score = score;
                    best_group = Some(group_index);
                }
            }

            match best_group {
                Some(index) => groups[index].push(candidate.clone()),
                None => {
                    let index = groups.len();
                    groups.push(vec![candidate.clone()]);
                    representatives.add(candidate_p, index);
                }
            }
        }

        let mut result: Vec<DuplicateGroup> = groups
            .into_iter()
            .filter(|group| group.len() > 1)
            .map(|group| {
                let representative = &group[0];
                let p_max = group
                    .iter()
                    .map(|file| {
                        hamming_distance(file.p_hash.unwrap(), representative.p_hash.unwrap())
                    })
                    .max()
                    .unwrap_or(0);
                let d_max = group
                    .iter()
                    .map(|file| {
                        hamming_distance(file.d_hash.unwrap(), representative.d_hash.unwrap())
                    })
                    .max()
                    .unwrap_or(0);
                DuplicateGroup {
                    kind: DuplicateGroupKind::Visual,
                    files: group,
                    maximum_p_hash_distance: Some(p_max),
                    maximum_d_hash_distance: Some(d_max),
                }
            })
            .collect();
        result.sort_by_key(|group| std::cmp::Reverse(group.files.len()));
        Ok(result)
    }
}

#[derive(Default)]
struct BkNode {    hash: u64,
    groups: Vec<usize>,
    children: HashMap<u32, BkNode>,
}

#[derive(Default)]
struct BkTree {
    root: Option<BkNode>,
}

impl BkTree {
    fn add(&mut self, hash: u64, group: usize) {
        let Some(root) = self.root.as_mut() else {
            self.root = Some(BkNode {
                hash,
                groups: vec![group],
                children: HashMap::new(),
            });
            return;
        };
        let mut current = root;
        loop {
            let distance = hamming_distance(hash, current.hash);
            if distance == 0 {
                current.groups.push(group);
                return;
            }
            if !current.children.contains_key(&distance) {
                current.children.insert(
                    distance,
                    BkNode {
                        hash,
                        groups: vec![group],
                        children: HashMap::new(),
                    },
                );
                return;
            }
            current = current.children.get_mut(&distance).unwrap();
        }
    }

    fn find(&self, hash: u64, maximum_distance: u32) -> Vec<usize> {
        let Some(root) = self.root.as_ref() else {
            return Vec::new();
        };
        let mut result = Vec::new();
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            let distance = hamming_distance(hash, node.hash);
            if distance <= maximum_distance {
                result.extend(node.groups.iter().copied());
            }
            let minimum = distance.saturating_sub(maximum_distance);
            let maximum = distance.saturating_add(maximum_distance);
            for (child_distance, child) in &node.children {
                if *child_distance >= minimum && *child_distance <= maximum {
                    pending.push(child);
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::PathBuf;

    fn create(name: &str, sha: &str, p_hash: u64, d_hash: u64, animated: bool) -> DuplicateFileRecord {
        DuplicateFileRecord {
            full_path: PathBuf::from(name),
            size_bytes: 100,
            last_write_time_utc: chrono::Utc.timestamp_opt(0, 0).unwrap(),
            sha256: sha.into(),
            p_hash: Some(p_hash),
            d_hash: Some(d_hash),
            is_animated: animated,
            width: 10,
            height: 10,
            format: "PNG".into(),
        }
    }

    #[test]
    fn find_exact_groups_groups_only_equal_sha256() {
        let files = [
            create("a.png", "AA", 0, 0, false),
            create("b.jpg", "AA", 0, 0, false),
            create("c.png", "BB", 0, 0, false),
        ];

        let groups = DuplicateMatcher::find_exact_groups(&files);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].kind, DuplicateGroupKind::Exact);
        assert_eq!(groups[0].files.len(), 2);
    }

    #[test]
    fn find_visual_groups_does_not_merge_animated_files() {
        let files = [
            create("a.gif", "AA", 0, 0, true),
            create("b.gif", "BB", 0, 0, true),
        ];

        assert!(DuplicateMatcher::find_visual_groups(&files, 8, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn find_visual_groups_uses_both_perceptual_distances() {
        let files = [
            create("a.png", "AA", 0, 0, false),
            create("b.png", "BB", 0b11, 0b1, false),
            create("c.png", "CC", 0b1111111111, 0, false),
        ];

        let groups = DuplicateMatcher::find_visual_groups(&files, 2, 2).unwrap();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
    }

    #[test]
    fn find_visual_groups_does_not_merge_transitive_similarity_chain() {
        let files = [
            create("a.png", "AA", 0b000, 0, false),
            create("b.png", "BB", 0b001, 0, false),
            create("c.png", "CC", 0b011, 0, false),
        ];

        let groups = DuplicateMatcher::find_visual_groups(&files, 1, 0).unwrap();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert!(!groups[0]
            .files
            .iter()
            .any(|file| file.full_path == PathBuf::from("c.png")));
    }

    #[test]
    fn hamming_distance_counts_different_bits() {
        assert_eq!(hamming_distance(0b1011, 0b0100), 4);
        assert_eq!(hamming_distance(0b1011, 0b1001), 1);
    }
}
