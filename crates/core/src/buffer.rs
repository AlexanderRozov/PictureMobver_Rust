use crate::models::ImageAsset;
use std::collections::VecDeque;

/// Bounded sliding window over an image source. The UI can append pages without
/// restarting the underlying scan; old entries are evicted when capacity is exceeded.
pub struct ImagePageBuffer {
    items: VecDeque<ImageAsset>,
    page_size: usize,
    capacity: usize,
    start_index: u64,
    completed: bool,
}

impl ImagePageBuffer {
    pub fn new(page_size: usize, max_buffered_items: usize) -> Result<Self, &'static str> {
        if page_size < 16 {
            return Err("page_size must be at least 16");
        }
        if max_buffered_items < page_size {
            return Err("max_buffered_items must be at least page_size");
        }
        Ok(Self {
            items: VecDeque::new(),
            page_size,
            capacity: max_buffered_items,
            start_index: 0,
            completed: false,
        })
    }

    pub fn items(&self) -> &VecDeque<ImageAsset> {
        &self.items
    }

    pub fn start_index(&self) -> u64 {
        self.start_index
    }

    pub fn is_completed(&self) -> bool {
        self.completed
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Appends up to one page from an iterator. Returns the number of appended items.
    pub fn load_next_page<I>(&mut self, source: &mut I) -> usize
    where
        I: Iterator<Item = ImageAsset>,
    {
        if self.completed {
            return 0;
        }
        let mut added = 0;
        while added < self.page_size {
            match source.next() {
                Some(asset) => {
                    self.items.push_back(asset);
                    added += 1;
                    while self.items.len() > self.capacity {
                        self.items.pop_front();
                        self.start_index += 1;
                    }
                }
                None => {
                    self.completed = true;
                    break;
                }
            }
        }
        added
    }

    pub fn mark_completed(&mut self) {
        self.completed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn asset(index: usize) -> ImageAsset {
        ImageAsset {
            id: index.to_string(),
            source_id: "test".into(),
            display_name: format!("{index}.png"),
            content_type: "image/png".into(),
            size_bytes: None,
            last_modified: Some(Utc::now()),
            local_path: None,
        }
    }

    #[test]
    fn pages_append_and_evict_old_items() {
        let mut buffer = ImagePageBuffer::new(16, 20).unwrap();
        let mut source = (0..50).map(asset);
        assert_eq!(buffer.load_next_page(&mut source), 16);
        assert_eq!(buffer.items().len(), 16);
        assert_eq!(buffer.load_next_page(&mut source), 16);
        assert_eq!(buffer.items().len(), 20);
        assert_eq!(buffer.start_index(), 12);
        assert_eq!(buffer.items().front().unwrap().id, "12");
    }

    #[test]
    fn completion_is_sticky() {
        let mut buffer = ImagePageBuffer::new(16, 16).unwrap();
        let mut source = (0..16).map(asset);
        assert_eq!(buffer.load_next_page(&mut source), 16);
        assert!(!buffer.is_completed());
        assert_eq!(buffer.load_next_page(&mut source), 0);
        assert!(buffer.is_completed());
        assert_eq!(buffer.load_next_page(&mut source), 0);
    }

    #[test]
    fn loads_consecutive_pages_without_restarting_source() {
        let mut buffer = ImagePageBuffer::new(16, 64).unwrap();
        let mut source = (0..40).map(asset);
        assert_eq!(buffer.load_next_page(&mut source), 16);
        assert_eq!(buffer.load_next_page(&mut source), 16);
        assert_eq!(buffer.load_next_page(&mut source), 8);
        assert_eq!(buffer.load_next_page(&mut source), 0);
        assert!(buffer.is_completed());
        assert_eq!(buffer.items().len(), 40);
        assert_eq!(buffer.items().back().unwrap().id, "39");
    }
}
