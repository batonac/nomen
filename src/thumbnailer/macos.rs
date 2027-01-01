//! Quick Look, which also uses the extensions that programs bring along.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use image::RgbaImage;
use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSError, NSString, NSURL};
use objc2_quick_look_thumbnailing::{
    QLThumbnailGenerationRequest, QLThumbnailGenerationRequestRepresentationTypes,
    QLThumbnailGenerator,
};

use objc2_uniform_type_identifiers::UTTypePNG;

use crate::preview::decode;

const TIME_LIMIT: Duration = Duration::from_secs(15);

pub fn picture(path: &Path, side: u32) -> Option<RgbaImage> {
    let folder = tempfile::Builder::new().prefix("nomen-").tempdir().ok()?;
    let output = folder.path().join("thumbnail.png");
    let (done, result) = mpsc::channel();
    autoreleasepool(|_| {
        let url = |path: &Path| Some(NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?)));
        let (source, target) = (url(path)?, url(&output)?);
        let size = CGSize { width: side.into(), height: side.into() };
        let block = RcBlock::new(move |error: *mut NSError| {
            // Nobody listens any more once the time is up.
            let _ = done.send(error.is_null());
        });
        // SAFETY: all arguments are valid, and the block may be called from
        // any thread, as it owns the sender.
        unsafe {
            let request =
                QLThumbnailGenerationRequest::initWithFileAtURL_size_scale_representationTypes(
                    QLThumbnailGenerationRequest::alloc(),
                    &source,
                    size,
                    1.0,
                    // Not the icon of its type.
                    QLThumbnailGenerationRequestRepresentationTypes::Thumbnail,
                );
            QLThumbnailGenerator::sharedGenerator()
                .saveBestRepresentationForRequest_toFileAtURL_asContentType_completionHandler(
                    &request, &target, UTTypePNG, &block,
                );
        }
        Some(())
    })?;
    if !result.recv_timeout(TIME_LIMIT).ok()? {
        return None;
    }
    decode(std::io::Cursor::new(std::fs::read(output).ok()?), side)
}
