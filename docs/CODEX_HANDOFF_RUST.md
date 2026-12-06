# Codex Developer Handoff — PictureMobver Rust

> Repository: `AlexanderRozov/PictureMobver_Rust`  
> Primary language: Rust (edition 2024)  
> Desktop UI: eframe/egui  
> Current working branch for the X WebView2 work: `feature/x-webview2-gallery`

This document is the entry point for a developer or Codex session. Read it before changing code. Treat the source tree and tests as authoritative; update this document when architecture or workflows change.

## 1. Product purpose

PictureMobver is a desktop image gallery and downloader. It combines local-folder browsing, remote Booru-style galleries, persistent downloads, image viewing, duplicate detection, retouching and compression. The Rust application is intended to converge feature-for-feature with the C# application, but implementations are native to each stack.

Do not assume that a feature in the C# repository exists in Rust, or vice versa. Verify both repositories independently.

## 2. Workspace layout

The root Cargo workspace contains four crates:

- `crates/core` — domain models, gallery contracts, sorting and other platform-independent rules.
- `crates/application` — application-level orchestration and use cases.
- `crates/infrastructure` — HTTP/source adapters, persistence, download transfer, codecs, caching and filesystem integration.
- `crates/app` — eframe/egui desktop UI, state, worker coordination and platform integration.

Important files (verify paths before editing; modules may be split over time):

- `crates/app/src/main.rs` — application composition, top-level state, event/worker orchestration, X WebView2 integration.
- `crates/app/src/gallery.rs` — gallery browser UI/state.
- `crates/app/src/viewer.rs` — full-size image viewer.
- `crates/app/src/loaders.rs` — bounded background image loading and decoding.
- `crates/app/src/download_all.rs`, `downloads.rs` — download workflows and queue UI.
- `crates/infrastructure/src/sources/` — source-specific providers (Danbooru, Gelbooru, E-Hentai, X, etc.).
- `crates/infrastructure/src/downloads/` — persistent queue and resumable transfer.
- `crates/infrastructure/src/imaging/` — image decoding and transformations.
- `crates/infrastructure/src/duplicates/` — hashing and duplicate matching.
- `crates/core/src/gallery.rs`, `models.rs` — contracts and data models.

## 3. Dependency rules

Keep dependencies flowing inward:

```
egui desktop app -> application -> core
                 -> infrastructure -> core
```

- Core must not depend on egui, eframe, HTTP clients, OS dialogs or filesystem UI concerns.
- Infrastructure implements core contracts and owns provider-specific/network/disk behavior.
- Application coordinates use cases; it should not parse provider HTML.
- App owns presentation and interaction, but must not duplicate provider parsing or transfer protocols.

Avoid adding a dependency when an existing workspace crate can do the job. Workspace dependencies are declared in root `Cargo.toml`.

## 4. Build, test and quality gates

Run from repository root:

```powershell
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

If a change is Windows-specific (Wry/WebView2, native dialogs, tray), also build/test on Windows. Do not claim a command passed unless it was actually run. CI status is not a substitute for local validation.

## 5. Gallery providers

Providers implement the gallery source contract in Core. Provider-specific parsing belongs in Infrastructure under `crates/infrastructure/src/sources/`.

Rules:
- Validate URL scheme and host before opening media.
- Keep source IDs stable and lowercase (for example, `gelbooru`, `e-hentai`).
- Parse malformed or unexpected HTML as a normal error; never panic on remote input.
- Do not use regex features unsupported by Rust's `regex` crate: look-around (lookahead/lookbehind) is unsupported. Prefer a bounded HTML parser or patterns without look-around.
- Avoid `unwrap()` on data derived from remote HTML or user input.
- Preserve pagination, source-specific rate limits and media URL resolution.
- Do not alter a provider the user explicitly asked to leave untouched without a direct request.

## 6. Download subsystem

The infrastructure download queue is persistent and provider-neutral. Provider adapters resolve source-specific media; the shared transfer service owns safe writes, retry/resume and integrity.

Invariants:
- Do not overwrite a completed original until the new transfer is validated.
- Keep partial files and checkpoints recoverable.
- Treat a 404/permanent missing file differently from a transient network failure.
- Bound concurrent work, channels, buffers and caches.
- UI scrolling/visibility must never decide whether a post is collected or downloaded.
- Avoid blocking the egui UI thread with HTTP, disk IO or decoding.

## 7. Image loading and viewer

`crates/app/src/loaders.rs` owns background source reads and decoding. The viewer should consume already-loaded data; do not introduce a second HTTP request merely to save the image.

When extending the viewer:
- Preserve original encoded bytes separately from decoded display textures.
- Default export dimensions to the original pixel dimensions.
- Display zoom/fit must not affect exported pixels.
- Crop coordinates must be mapped from the displayed image rectangle to source pixel coordinates, accounting for zoom and letterboxing.
- Crop must not mutate the original image or the gallery item.
- Format conversion must be explicit and tested (PNG/JPEG/WebP are available through the workspace `image` crate).
- Preserve animated originals when saving unchanged. If crop or conversion cannot preserve animation, clearly apply the operation to the current frame and make that behavior explicit in UI.

## 7A. Page-backed gallery providers and sequential viewer loading

A gallery item is not necessarily a direct media URL. The provider contract distinguishes:
- gallery/container page URL (GalleryPost.file_url);
- preview URL (preview_url);
- the actual image bytes used by the full-size viewer.

GallerySourceProvider::open_viewer_read(post, max_bytes) is the provider-owned resolution entry point. Its default implementation reads the direct media URL. Page-backed sources override it and resolve the page to the actual displayed image. E-Hentai does this as gallery page -> first /s/... image page -> image URL -> bounded image bytes. Do not pass E-Hentai gallery HTML to the image decoder. Keep the full-gallery archive/download workflow separate from opening or saving one image.

Sequential loading is a strict state machine:
1. request current gallery item;
2. wait for a matching completed viewer result (not a thumbnail/preview);
3. keep the decoded image visible briefly;
4. save the exact original encoded bytes, or convert those bytes to the selected format;
5. only then advance.
A rejected bounded-queue request is backpressure, not a load failure: retry it. Polling must request repaint while waiting. Stale results must never complete the current item. Pause preserves the current item; Stop prevents further advances. Never run this workflow through the download slots.



E-Hentai archive download details (keep these invariants):
- The persistent queue contains one durable item per gallery, not one item per image. The provider streams gallery-list pages and downloads each image sequentially; it must not first allocate a Vec of all image-page URLs.
- The image directory contains only numbered image files. The checkpoint manifest is a sibling file beside the directory (e-hentai_<gallery-id>.manifest.txt), never inside the returned image directory, because callers and tests treat that directory as media-only.
- Completed numbered files are verified and skipped on retry. Each current image is written to a .part file and atomically renamed only after a non-empty successful transfer. An interrupted .part is overwritten on retry; completed images are not fetched again.
- The manifest is atomically replaced after each image and records gallery identity, expected count when available, processed index, current listing page and completion. The SQLite queue row remains Pending until the entire gallery is complete, so process crashes naturally retry the gallery and resume from its completed files.
- Queue pause must be checked between images and during chunked media reads. A cancelled archive returns to Pending, not Failed. Never hold a gallery worker slot while sleeping for rate-limit backoff.
- Sequential viewer mode opens one indexed /s/ image page at a time through provider.open_viewer_read_at; it does not create one queue item per page or prefetch all image bytes. It saves a distinct numbered output for each page and then advances to the next gallery.

Multi-image containers need one further provider capability before broad rollout: enumerate stable viewer media items from a gallery/project (for example, each E-Hentai /s/ page), then resolve each item to its current media URL only when it is opened. A direct H@H image URL is temporary and must not be persisted as the identity of the item. Keep archive retrieval, page enumeration, and per-image media reads as separate operations. The current E-Hentai viewer resolver opens the first individual image only; full per-gallery page enumeration is a follow-up and must not be described as complete.

Target cross-site model: GalleryPost (search result/container) -> provider EnumerateViewerMedia(post) -> stable GalleryMediaItem list -> provider OpenViewerMedia(item) -> encoded bytes -> shared viewer/save pipeline. A normal booru post returns one media item; a portfolio project may return multiple attachments; a gallery host may return hundreds or thousands of pages. Pagination must be bounded and streamed/batched, never materialize every full-size image in memory.
Future page-backed sources (ArtStation and other portfolio/gallery sites) must implement the same provider contract rather than adding website-specific logic to the viewer. Use documented/authorized APIs or explicit user-provided exports. ArtStation's current Terms restrict scraping/automated collection except where expressly permitted; do not bypass access controls, login gates, or rate limits. Keep authentication/session support separate from media resolution and only add it when a supported, user-authorized mechanism exists.

Keep source files below 1,000 lines where practical. Split by responsibility (provider, page parser, viewer resolver, UI, queue/search worker, tests); do not create giant catch-all files. The C# window is a partial class split by feature; Rust gallery UI/search modules are split under crates/app/src/gallery/.
## 8. X WebView2 collector

The X collector is a separate workflow from the ordinary gallery providers. It uses WebView2/Wry on Windows and sends captured post batches to the Rust app through IPC.

Expected behavior:
- Discover posts from the rendered timeline; continue until the timeline stops yielding new posts, not merely until a displayed post count is reached.
- Process batches (default 10 posts): collect a batch, enqueue/download all eligible media in that batch, then continue.
- Posts without images count toward the batch size.
- Multiple images in a post are all eligible.
- Quoted posts follow the explicit include-quoted setting.
- Exclude avatars, banners and unrelated profile images.
- Keep post count, posts-with-images, image count and queue/download counts distinct.
- A failed/unavailable image must not permanently block the next batch.
- The destination folder must be visible and validated before starting.

Diagnostic log:
- `%APPDATA%\\PictureMobver\\x-collection.log` (same application-data folder as the database).
- Never log cookies, auth tokens, post text or private media URLs.
- Trace the chain from IPC -> parsed posts -> extracted media -> queue enqueue -> worker -> saved file.

## 9. Performance and reliability rules

- Keep channels bounded and define backpressure behavior.
- Avoid unbounded vectors of decoded image buffers.
- Do not poll or scan the filesystem repeatedly from the UI frame loop.
- Do not spawn one unbounded thread per item.
- Keep image decode and network IO off the UI thread.
- Make cancellation and shutdown explicit.
- Do not add automatic filesystem watchers for duplicate detection unless specifically requested; the user prefers explicit/manual scanning.

## 10. Git and collaboration rules

- Work on the explicitly selected feature branch. Current X work branch: `feature/x-webview2-gallery`.
- Do not push changes to `main` unless the user explicitly asks.
- Do not delete old branches without explicit permission.
- Keep commits focused and descriptive.
- Do not introduce unrelated gallery sources or broad refactors while fixing a focused bug.
- Before editing, inspect current branch files and their latest SHA; do not base edits on stale copies.
- After editing, inspect the diff, run formatting/check/tests and report exact commit IDs and CI status.

## 11. Current known work / open issues

- X WebView2 collector and batch downloader are under active development; verify actual end-to-end download behavior rather than treating successful scrolling as success.
- Viewer Save retains original encoded bytes, supports configured destination and Save As, and offers Original/PNG/JPEG/WebP for static images. Animated GIF/WebP are saved from original bytes without re-encoding. Crop is intentionally deferred.
- Sequential gallery loading uses the full-size viewer bytes and a provider-level resolver; E-Hentai gallery pages resolve to the first individual image page for viewer display. Verify the full wait/save/advance state machine in CI and with real providers.
- Rust regex panic fixes are being applied to E-Hentai and Gelbooru patterns that used unsupported look-around.
- Keep this list current as work is completed. Do not state that a feature is complete based only on UI controls being present.

## 12. Codex task protocol

For every task:
1. Read this file and the relevant module(s).
2. Confirm the current branch and working-tree/remote state.
3. Identify the owning layer before changing code.
4. Make the smallest coherent change; preserve existing behavior.
5. Add/update tests for parsing, transformations, state transitions or persistence.
6. Run `cargo fmt`, `cargo check`, and relevant tests.
7. Inspect the final diff for accidental unrelated edits.
8. Report what changed, what was tested, what remains unverified, and the exact branch/commit.
