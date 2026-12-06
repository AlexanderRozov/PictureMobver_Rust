use super::*;

pub(super) fn normalize_extension(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() { String::new() }
    else if value.starts_with('.') { value }
    else { format!(".{value}") }
}

pub(super) fn search_worker(
    providers: Vec<Arc<dyn GallerySourceProvider>>,
    query: String,
    page_size: u32,
    excluded_tags: Vec<String>,
    tx: Sender<SearchEvent>,
    cancel: Arc<AtomicBool>,
) {
    let mut handles = Vec::new();
    for provider in providers {
        let query = query.clone();
        let excluded_tags = excluded_tags.clone();
        let tx = tx.clone();
        let cancel = cancel.clone();
        handles.push(std::thread::spawn(move || {
            let source = provider.source_id().to_string();
            run_provider_search(
                provider.as_ref(),
                &query,
                page_size,
                &excluded_tags,
                &tx,
                &cancel,
                &source,
            );
            let _ = tx.send(SearchEvent::Finished { source });
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
}

/// Mirrors the C# gallery scan: pages are fetched four at a time, and Gelbooru
/// searches that hit the server's fixed search window continue from the lowest
/// post ID with `id:<min sort:id:desc`.
pub(super) fn run_provider_search(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    excluded_tags: &[String],
    tx: &Sender<SearchEvent>,
    cancel: &AtomicBool,
    source: &str,
) {
    // The C# gallery always starts a full scan at page 1; the "start page"
    // setting belongs to Download all, which has its own engine.
    let can_cursor = source.eq_ignore_ascii_case("gelbooru")
        && !query
            .split_whitespace()
            .any(|term| term.to_ascii_lowercase().starts_with("id:"));
    let stable_terms = query
        .split_whitespace()
        .filter(|term| {
            let lower = term.to_ascii_lowercase();
            !lower.starts_with("sort:") && !lower.starts_with("order:")
        })
        .collect::<Vec<_>>();
    let stable_query = stable_terms.join(" ");
    let mut active_query = if can_cursor {
        format!("{stable_query} sort:id:desc").trim().to_string()
    } else {
        query.to_string()
    };
    let mut cursor_windows = 0u32;
    // C# deduplicates posts by ID across the whole provider result set, including
    // ID-continuation windows.
    let mut seen_post_ids: HashSet<i64> = HashSet::new();

    loop {
        let mut chunk_posts: Vec<GalleryPost> = Vec::new();
        let mut last_page_number = 1u32;
        let mut stop = false;
        let mut first_page_number = 1u32;

        while first_page_number <= GALLERY_SEARCH_SAFETY_PAGE_LIMIT && !stop {
            if cancel.load(Ordering::SeqCst) {
                return;
            }

            let page_numbers: Vec<u32> = (0..GALLERY_SEARCH_PAGE_CONCURRENCY)
                .map(|offset| first_page_number.saturating_add(offset))
                .filter(|page| *page <= GALLERY_SEARCH_SAFETY_PAGE_LIMIT)
                .collect();
            let results = fetch_gallery_pages(
                provider,
                &active_query,
                page_size,
                &page_numbers,
                cancel,
            );

            for (number, result) in results {
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        if !cancel.load(Ordering::SeqCst) {
                            let _ = tx.send(SearchEvent::Error {
                                source: source.to_string(),
                                message: format!("page {number}: {error}"),
                            });
                        }
                        return;
                    }
                };

                let has_more = result.has_more;
                let total_pages = result.total_pages;
                let provider_still_has_pages =
                    total_pages.is_some_and(|total| (number as i32) < total);
                let page_is_empty = result.posts.is_empty();

                // Keep a provider-wide deduplicated list for the Gelbooru window
                // boundary, exactly like C# `seenPostIds` / `chunkPosts`.
                let mut unique_posts = Vec::with_capacity(result.posts.len());
                for post in result.posts {
                    if seen_post_ids.insert(post.id) {
                        unique_posts.push(post);
                    }
                }
                chunk_posts.extend(unique_posts.iter().cloned());

                let filtered = unique_posts
                    .into_iter()
                    .filter(|post| {
                        !GalleryPostTagFilter::is_excluded_by_tags(post, excluded_tags)
                    })
                    .collect::<Vec<_>>();

                last_page_number = number;
                let page = GallerySearchPage {
                    posts: filtered,
                    page: number,
                    has_more,
                    total_count: result.total_count,
                    is_total_count_exact: result.is_total_count_exact,
                    total_pages,
                };
                let _ = tx.send(SearchEvent::Page {
                    source: source.to_string(),
                    page,
                });

                if page_is_empty {
                    stop = true;
                    break;
                }
                if !has_more && !provider_still_has_pages {
                    stop = true;
                    break;
                }
                if total_pages.is_some_and(|total| (number as i32) >= total) {
                    stop = true;
                    break;
                }
            }

            if stop {
                break;
            }
            first_page_number =
                first_page_number.saturating_add(GALLERY_SEARCH_PAGE_CONCURRENCY);
        }

        // If the loop exhausted the safety page budget without reaching a natural
        // end, report it the same way C# does.
        if !stop {
            let _ = tx.send(SearchEvent::Error {
                source: source.to_string(),
                message: format!(
                    "Safety limit reached ({GALLERY_SEARCH_SAFETY_PAGE_LIMIT} pages)."
                ),
            });
            return;
        }

        if !can_cursor {
            return;
        }
        let min_post_id = chunk_posts.iter().map(|post| post.id).min().unwrap_or(0);
        let reached_boundary = chunk_posts.len() >= GELBOORU_SEARCH_WINDOW_LIMIT
            || (last_page_number >= 200 && !chunk_posts.is_empty());
        let should_continue = reached_boundary
            && min_post_id > 0
            && cursor_windows < MAX_GELBOORU_CURSOR_WINDOWS;
        if !should_continue {
            return;
        }
        cursor_windows += 1;
        active_query = format!("{stable_query} id:<{min_post_id} sort:id:desc")
            .trim()
            .to_string();
    }
}

pub(super) fn fetch_gallery_pages(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    page_numbers: &[u32],
    cancel: &AtomicBool,
) -> Vec<(u32, Result<GallerySearchPage, String>)> {
    let mut results = Vec::with_capacity(page_numbers.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(page_numbers.len());
        for &page_number in page_numbers {
            handles.push(scope.spawn(move || {
                (
                    page_number,
                    fetch_gallery_page(provider, query, page_size, page_number, cancel),
                )
            }));
        }
        for handle in handles {
            if let Ok(result) = handle.join() {
                results.push(result);
            }
        }
    });
    results.sort_by_key(|(page_number, _)| *page_number);
    results
}

pub(super) fn fetch_gallery_page(
    provider: &dyn GallerySourceProvider,
    query: &str,
    page_size: u32,
    page_number: u32,
    cancel: &AtomicBool,
) -> Result<GallerySearchPage, String> {
    let request = GallerySearchRequest {
        tags: query.to_string(),
        page: page_number,
        page_size,
    };
    let mut last_error = String::new();
    for attempt in 1..=3 {
        if cancel.load(Ordering::SeqCst) {
            return Err("Search stopped.".into());
        }
        match provider.search(&request) {
            Ok(value) => return Ok(value),
            Err(error) => {
                last_error = error;
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        750 * attempt as u64,
                    ));
                }
            }
        }
    }
    Err(last_error)
}
