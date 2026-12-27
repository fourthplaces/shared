//! A page that is a picture (design 7.6): the input type of a `Prompt<Picture, O>`. The caller hands one page as a one-page PDF and a prompt that says what
//! to copy out of it; a model that can see files writes the words as a typed answer. It is the same asking as any other `json` call (the
//! answer-or-declined wrapper, one attempt per model in the prompt's order, one repair ask, the hold, the receipts), with the page attached to
//! the request. There is no second way to ask: the page is a field of the one request.
//!
//! A page is sent as a PDF and never as its image, because the image inside a scanned page may be in a codec nobody here decodes (JBIG2),
//! while a model that takes a file takes a PDF. The request pins OpenRouter's `native` PDF engine: left unnamed, a model that cannot take
//! the file falls back to the `mistral-ocr` plugin, a per-page fee billed outside tokens that `Rates` cannot price, so a model that cannot
//! take it must fail with a status instead (`openrouter.rs`).

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;

use crate::answer::{OurSide, Reason};
use crate::layout;
use crate::prompt::Asked;
use crate::seal::{self, Laid};

/// Supported raster image formats for standalone visual OCR through [`Picture::image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    Webp,
    Gif,
}

impl ImageFormat {
    fn media_type(self) -> &'static str {
        match self {
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Png => "image/png",
            ImageFormat::Webp => "image/webp",
            ImageFormat::Gif => "image/gif",
        }
    }

    fn data_url_prefix(self) -> &'static str {
        match self {
            ImageFormat::Jpeg => "data:image/jpeg;base64,",
            ImageFormat::Png => "data:image/png;base64,",
            ImageFormat::Webp => "data:image/webp;base64,",
            ImageFormat::Gif => "data:image/gif;base64,",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PictureKind {
    PdfPage,
    Image(ImageFormat),
}

/// One visual input (either a one-page PDF or a standalone image) sent to a sight-capable model.
/// A `Picture` is one page or image on its maker's word: this crate does not open the PDF or decode
/// the raster bytes. What a request can carry is bounded by `MAX_BYTES`.
#[derive(Clone, Debug)]
pub struct Picture {
    kind: PictureKind,
    bytes: Bytes,
}

impl Picture {
    /// The most bytes of one visual input sent, 4 MiB. Over it, the call ends `InputTooBig`, free,
    /// before any hold.
    const MAX_BYTES: usize = 4 * 1024 * 1024;

    pub fn pdf_page(pdf: Bytes) -> Picture {
        Picture { kind: PictureKind::PdfPage, bytes: pdf }
    }

    pub fn image(format: ImageFormat, bytes: Bytes) -> Picture {
        Picture { kind: PictureKind::Image(format), bytes }
    }

    pub(crate) fn is_pdf(&self) -> bool {
        matches!(self.kind, PictureKind::PdfPage)
    }

    pub(crate) fn media_type(&self) -> &'static str {
        match self.kind {
            PictureKind::PdfPage => "application/pdf",
            PictureKind::Image(format) => format.media_type(),
        }
    }

    pub(crate) fn base64_data(&self) -> String {
        STANDARD.encode(&self.bytes)
    }

    fn data_url_prefix(&self) -> &'static str {
        match self.kind {
            PictureKind::PdfPage => DATA_URL_PREFIX,
            PictureKind::Image(format) => format.data_url_prefix(),
        }
    }

    /// The request's base64 data URL (`file_data` for a PDF page, `image_url.url` for a raster image).
    pub(crate) fn data_url(&self) -> String {
        format!("{}{}", self.data_url_prefix(), STANDARD.encode(&self.bytes))
    }

    /// The length of `data_url`, without making it: what the request holds for the page is sized on the page's count, so the request's
    /// text bytes are the body less this.
    pub(crate) fn data_url_len(&self) -> usize {
        self.data_url_prefix().len() + self.bytes.len().div_ceil(3) * 4
    }
}

const DATA_URL_PREFIX: &str = "data:application/pdf;base64,";

impl seal::Asked for Picture {
    fn lay_out(&self) -> Result<Laid, Reason> {
        if self.bytes.is_empty() {
            return Err(Reason::OnOurSide(OurSide::PAGE_EMPTY));
        }
        if self.bytes.len() > Picture::MAX_BYTES {
            return Err(Reason::InputTooBig);
        }
        Ok(Laid { cached_prefix: None, user: layout::picture_user().to_owned(), picture: Some(self.clone()), value: None })
    }
}

impl Asked for Picture {
    const NEEDS_SIGHT: bool = true;
    type Described = ();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LUNA;
    use crate::openrouter::encode;
    use crate::vendor::WriteCall;
    use serde_json::{json, Value};
    use std::sync::Arc;

    fn call(picture: Option<Picture>) -> WriteCall {
        WriteCall {
            model: LUNA,
            system: "Copy the words.".to_owned(),
            turns: Arc::from([crate::chat::Turn::User { text: layout::picture_user().to_owned() }]),
            max_tokens: 100,
            schema_name: "t",
            schema: Arc::new(json!({ "type": "object" })),
            picture,
            cached_prefix: None,
            repair: None,
            tools: None,
            input: None,
        }
    }

    fn at<'a>(value: &'a Value, path: &str) -> &'a Value {
        value.pointer(path).unwrap_or_else(|| panic!("the request has no {path}"))
    }

    fn body(call: &WriteCall) -> Value {
        let Ok(bytes) = encode(call) else { panic!("the request was not written") };
        let Ok(value) = serde_json::from_slice(&bytes) else { panic!("the request is not JSON") };
        value
    }

    #[test]
    fn a_page_rides_as_a_file_part_and_the_pdf_engine_is_pinned_to_the_models_own() {
        let page = Picture::pdf_page(Bytes::from_static(b"%PDF-1.4 one page"));
        let sent = body(&call(Some(page.clone())));
        assert_eq!(at(&sent, "/messages/1/role"), "user");
        assert_eq!(at(&sent, "/messages/1/content/0"), &json!({ "type": "text", "text": layout::picture_user() }));
        assert_eq!(at(&sent, "/messages/1/content/1/type"), "file");
        assert_eq!(at(&sent, "/messages/1/content/1/file/filename"), "page.pdf");
        assert_eq!(at(&sent, "/messages/1/content/1/file/file_data"), &json!(page.data_url()));
        assert!(page.data_url().starts_with("data:application/pdf;base64,JVBERi0x"), "the page is not a base64 PDF data URL");
        // Left unnamed, a model that cannot take the file would be read by `mistral-ocr`, a per-page fee outside tokens.
        assert_eq!(at(&sent, "/plugins"), &json!([{ "id": "file-parser", "pdf": { "engine": "native" } }]));
        // And our text still goes only to vendors that do not keep it.
        assert_eq!(at(&sent, "/provider/data_collection"), "deny");
    }

    #[test]
    fn an_ask_with_no_page_is_the_ask_it_always_was() {
        let sent = body(&call(None));
        assert_eq!(at(&sent, "/messages/1"), &json!({ "role": "user", "content": layout::picture_user() }));
        assert!(sent.get("plugins").is_none(), "a text ask named a PDF engine");
    }

    #[test]
    fn the_length_the_hold_subtracts_is_the_length_of_the_data_url() {
        for len in [0_usize, 1, 2, 3, 4, 1000, 37_001] {
            let page = Picture::pdf_page(Bytes::from(vec![7_u8; len]));
            assert_eq!(page.data_url_len(), page.data_url().len(), "{len} bytes");
        }
    }

    /// OpenRouter's own reply to the 2005 fixture page sent to Haiku 5.5 (2026-10-09, `tests/recorded/openrouter-picture-haiku-200.json`, whole).
    const RECORDED_REPLY: &str = include_str!("../tests/recorded/openrouter-picture-haiku-200.json");

    #[test]
    fn a_recorded_reply_to_a_page_is_read_as_the_model_served_it_and_books_the_cost_it_states() {
        let Ok(reply) = crate::openrouter::read_reply(RECORDED_REPLY.as_bytes()) else { panic!("the recorded reply was not read") };
        assert_eq!(reply.served_as.as_deref(), Some(crate::models::HAIKU_5_5.slug()));
        assert_eq!(reply.finish, crate::vendor::Finish::Stop);
        assert!(!reply.vendor_refused);
        // `usage.cost` 0.0006776 dollars, rounded UP to the micro-dollar so a stated cost is never booked below what was charged.
        let Ok(stated) = budget::Usd::from_micro_usd(678) else { panic!("678 micro-dollars is a sum") };
        assert_eq!(reply.cost, crate::money::Bill::stated(stated));
        let Ok(Value::Object(wrapper)) = serde_json::from_str::<Value>(&reply.content) else { panic!("the content is not the wrapper") };
        assert!(wrapper.get("declined").is_some_and(Value::is_null));
        let paragraphs = wrapper.get("answer").and_then(|answer| answer.get("paragraphs")).and_then(Value::as_array).map(Vec::len);
        assert_eq!(paragraphs, Some(22));
    }
}
