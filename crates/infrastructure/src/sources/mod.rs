pub mod danbooru;
pub mod e621_yandere;
pub mod ehentai;
pub mod gelbooru;
pub mod http;
pub mod local_folder;
pub mod x_webview;

pub use danbooru::{DanbooruGalleryProvider, ParsedQuery};
pub use e621_yandere::{E621GalleryProvider, YandereGalleryProvider};
pub use ehentai::EHentaiGalleryProvider;
pub use gelbooru::GelbooruGalleryProvider;
pub use local_folder::LocalFolderImageSourceProvider;
pub use x_webview::XWebViewGalleryProvider;

use picturemobver_core::gallery::GallerySourceProvider;
use std::sync::Arc;

/// Creates the same six providers as the C# application.
pub fn default_gallery_providers() -> Result<Vec<Arc<dyn GallerySourceProvider>>, String> {
    Ok(vec![
        Arc::new(DanbooruGalleryProvider::new("https://danbooru.donmai.us")?),
        Arc::new(GelbooruGalleryProvider::gelbooru()?),
        Arc::new(E621GalleryProvider::new()?),
        Arc::new(YandereGalleryProvider::new()?),
        Arc::new(GelbooruGalleryProvider::rule34()?),
        Arc::new(EHentaiGalleryProvider::new()?),
    ])
}

pub fn apply_rule34_credentials(
    providers: &[Arc<dyn GallerySourceProvider>],
    api_key: Option<String>,
    user_id: Option<String>,
) {
    for provider in providers {
        if provider.source_id().eq_ignore_ascii_case("rule34") {
            provider.set_credentials(api_key.clone(), user_id.clone());
        }
    }
}
