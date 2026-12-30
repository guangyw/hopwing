use std::io::Cursor;
use std::sync::{LazyLock, Mutex};

use anyhow::{Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageError, ImageFormat, ImageReader, Limits,
};
use serde_json::{Map, Value};
use tiktoken_rs::{CoreBPE, cl100k_base};

const MAX_BASE64_CHARS: usize = 50 * 1024 * 1024;
const DATA_IMAGE: &str = "data:image/";
const MAX_SIDE: u32 = 16_384;
const OUTPUT_SIDE: u32 = 1_024;
const PNG_TARGET_BYTES: usize = 1024 * 1024;
const IMAGE_TOKEN_RESERVE: u64 = 1_200;
const DOCUMENT_ERROR: &str =
    "document sources must use locally bounded text/plain text or content blocks";

/// Only walk message content and tool outputs, never schemas, arguments or metadata.
pub fn harden(body: &mut Value, enabled: bool, max_pixels: u64) -> Result<bool> {
    if let Some(messages) = body.get_mut("messages") {
        harden_list(messages, enabled, max_pixels)
    } else if let Some(input) = body.get_mut("input") {
        harden_list(input, enabled, max_pixels)
    } else {
        harden_part(body, enabled, max_pixels)
    }
}

fn harden_list(items: &mut Value, enabled: bool, max_pixels: u64) -> Result<bool> {
    let mut vision = false;
    if let Some(items) = items.as_array_mut() {
        for item in items {
            vision |= harden_part(item, enabled, max_pixels)?;
        }
    }
    Ok(vision)
}

fn harden_part(part: &mut Value, enabled: bool, max_pixels: u64) -> Result<bool> {
    let field = match part["type"].as_str() {
        Some("image" | "input_image" | "image_url") => {
            if enabled {
                harden_image(part, max_pixels)?;
            }
            return Ok(true);
        }
        Some("function_call_output" | "custom_tool_call_output") => "output",
        Some("message" | "tool_result") => "content",
        _ if part.get("role").is_some() => "content",
        _ => return Ok(false),
    };
    match part.get_mut(field) {
        Some(items) => harden_list(items, enabled, max_pixels),
        None => Ok(false),
    }
}

fn supported_media_type(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("image/jpeg" | "image/png" | "image/gif" | "image/webp")
    )
}

fn harden_image(part: &mut Value, max_pixels: u64) -> Result<()> {
    if let Some(source) = part.get_mut("source")
        && source["type"] == "base64"
    {
        ensure!(
            supported_media_type(&source["media_type"]),
            "image processing failed"
        );
        let data = source["data"]
            .as_str()
            .ok_or_else(|| anyhow!("image processing failed"))?;
        let (mime, encoded) = harden_base64(data, max_pixels)?;
        source["media_type"] = mime.into();
        source["data"] = encoded.into();
    }

    let Some(image) = part.get_mut("image_url") else {
        return Ok(());
    };
    let url = if image.is_object() {
        image.get_mut("url")
    } else {
        Some(image)
    };
    if let Some(Value::String(uri)) = url
        && uri
            .get(..DATA_IMAGE.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(DATA_IMAGE))
    {
        let (_, data) = uri
            .split_once(',')
            .filter(|(h, _)| h.split(';').any(|s| s.eq_ignore_ascii_case("base64")))
            .ok_or_else(|| anyhow!("inline images must be base64 data URIs"))?;
        let (mime, encoded) = harden_base64(data, max_pixels)?;
        *uri = format!("data:{mime};base64,{encoded}");
    }
    Ok(())
}

fn image_error(err: ImageError) -> anyhow::Error {
    match err {
        ImageError::Limits(_) => anyhow!("inline image is too large"),
        _ => anyhow!("inline image could not be processed"),
    }
}

fn harden_base64(data: &str, max_pixels: u64) -> Result<(&'static str, String)> {
    ensure!(
        data.len() <= MAX_BASE64_CHARS,
        "inline image base64 payload is too large"
    );
    // Avoid concurrent full-size pixel buffers across blocking request workers.
    static DECODE: Mutex<()> = Mutex::new(());
    let _guard = DECODE.lock().unwrap_or_else(|err| err.into_inner());
    let raw = STANDARD
        .decode(data)
        .map_err(|_| anyhow!("inline image contains invalid base64"))?;
    let format = match image::guess_format(&raw) {
        Ok(
            format @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP),
        ) => format,
        _ => bail!("inline image is not JPEG, PNG, GIF, or WEBP"),
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    let mut reader = ImageReader::with_format(Cursor::new(raw), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    ensure!(
        width > 0 && height > 0,
        "inline image dimensions are invalid"
    );
    ensure!(
        u64::from(width) * u64::from(height) <= max_pixels,
        "inline image exceeds the pixel limit"
    );
    limits.reserve(decoder.total_bytes()).map_err(image_error)?;
    decoder.set_limits(limits).map_err(image_error)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(image_error)?;
    if width.max(height) > OUTPUT_SIDE {
        image = image.resize(
            OUTPUT_SIDE,
            OUTPUT_SIDE,
            image::imageops::FilterType::Lanczos3,
        );
    }
    let (mime, output) = encode_image(image, PNG_TARGET_BYTES).map_err(image_error)?;
    Ok((mime, STANDARD.encode(output)))
}

fn encode_image(
    mut image: DynamicImage,
    png_target: usize,
) -> image::ImageResult<(&'static str, Vec<u8>)> {
    let mut output = Vec::new();
    if image.color().has_alpha() {
        let mut rgba = image.into_rgba8();
        if rgba.pixels().any(|p| p[3] != 255) {
            PngEncoder::new_with_quality(&mut output, CompressionType::Best, FilterType::Adaptive)
                .write_image(
                    &rgba,
                    rgba.width(),
                    rgba.height(),
                    image::ExtendedColorType::Rgba8,
                )?;
            if output.len() <= png_target {
                return Ok(("image/png", output));
            }
            output.clear();
            // Composite over white before dropping transparency for JPEG.
            for pixel in rgba.pixels_mut() {
                let alpha = u16::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = (255 - ((255 - u16::from(*channel)) * alpha + 127) / 255) as u8;
                }
            }
        }
        image = DynamicImage::ImageRgba8(rgba);
    }
    JpegEncoder::new_with_quality(&mut output, 70).encode_image(&image.into_rgb8())?;
    Ok(("image/jpeg", output))
}

/// Advisory, local estimate for the explicit Messages count endpoint only.
pub fn count_tokens(body: &Value, model: &str) -> Result<u64> {
    let mut raw = 3 + content_tokens(&body["system"])? + content_tokens(&body["messages"])?;
    for key in ["tools", "tool_choice", "output_config"] {
        raw += structured(&body[key]);
    }
    let model = model.to_ascii_lowercase();
    let factor = if ["claude", "opus", "sonnet", "haiku"]
        .iter()
        .any(|name| model.contains(name))
    {
        1.25
    } else if model.contains("gemini") {
        1.15
    } else {
        1.05
    };
    Ok(((raw as f64 / factor).ceil() as u64).max(1))
}

fn text_tokens(text: &str) -> u64 {
    static ENCODER: LazyLock<Option<CoreBPE>> = LazyLock::new(|| cl100k_base().ok());
    match ENCODER.as_ref() {
        Some(encoder) => encoder.encode_ordinary(text).len() as u64,
        None => (text.chars().count() as u64).div_ceil(4).max(1),
    }
}

fn structured(value: &Value) -> u64 {
    if value.is_null() {
        0
    } else {
        text_tokens(&value.to_string())
    }
}

fn content_tokens(value: &Value) -> Result<u64> {
    let fields = match value {
        Value::String(text) => return Ok(text_tokens(text)),
        Value::Array(items) => return items.iter().map(content_tokens).sum(),
        Value::Object(fields) => fields,
        _ => return Ok(structured(value)),
    };
    match value["type"].as_str() {
        Some("image") => Ok(IMAGE_TOKEN_RESERVE),
        Some("document") => {
            let tokens =
                document_tokens(&value["source"]).ok_or_else(|| anyhow!(DOCUMENT_ERROR))?;
            Ok(tokens + structured(&value["title"]) + structured(&value["context"]))
        }
        Some("text") if let Some(text) = value["text"].as_str() => Ok(text_tokens(text)),
        _ if fields.contains_key("content") => {
            let rest: Map<_, _> = fields
                .iter()
                .filter(|(k, _)| *k != "content")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Ok(content_tokens(&value["content"])? + structured(&Value::Object(rest)))
        }
        _ => Ok(structured(value)),
    }
}

fn document_image(source: &Value) -> bool {
    let Some(fields) = source.as_object() else {
        return false;
    };
    match source["type"].as_str() {
        Some("base64") => {
            fields.len() == 3
                && supported_media_type(&source["media_type"])
                && source["data"].is_string()
        }
        Some("url") => fields.len() == 2 && source["url"].is_string(),
        Some("file") => fields.len() == 2 && source["file_id"].is_string(),
        _ => false,
    }
}

fn document_tokens(source: &Value) -> Option<u64> {
    let fields = source.as_object()?;
    if fields.len() == 3 && source["type"] == "text" && source["media_type"] == "text/plain" {
        return Some(text_tokens(source["data"].as_str()?));
    }
    if fields.len() != 2 || source["type"] != "content" {
        return None;
    }
    let content = &source["content"];
    if let Some(text) = content.as_str() {
        return Some(text_tokens(text));
    }
    let mut total = 0;
    for block in content.as_array()? {
        let fields = block.as_object()?;
        let only = |keys: &[&str]| fields.keys().all(|k| keys.contains(&k.as_str()));
        total += match block["type"].as_str()? {
            "text" if only(&["type", "text", "cache_control", "citations"]) => {
                text_tokens(block["text"].as_str()?)
            }
            "image"
                if only(&["type", "source", "cache_control"])
                    && document_image(&block["source"]) =>
            {
                IMAGE_TOKEN_RESERVE
            }
            _ => return None,
        };
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use serde_json::json;

    fn fixture(format: ImageFormat, width: u32, alpha: u8) -> String {
        let image = RgbaImage::from_pixel(width, 16, Rgba([255, 0, 0, alpha]));
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, format)
            .unwrap();
        STANDARD.encode(bytes.into_inner())
    }

    #[test]
    fn only_message_and_tool_result_images_are_visited() {
        let image = json!({"type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": fixture(ImageFormat::Png, 16, 255)
        }});
        let document =
            json!({"type": "document", "source": {"type": "content", "content": [image]}});
        let mut body = json!({
            "messages": [{"role": "user", "content": [document, {"type": "tool_use", "input": image}]}],
            "metadata": image, "tools": [{"input_schema": image}], "system": [image],
        });
        let original = body.clone();
        assert!(!harden(&mut body, true, 1).unwrap());
        assert_eq!(body, original);

        body["messages"][0]["content"] =
            json!([image, {"type": "tool_result", "content": [image]}]);
        let original = body.clone();
        assert!(harden(&mut body, false, 1).unwrap());
        assert_eq!(body, original);
        assert!(harden(&mut body, true, 256).unwrap());
        let blocks = &body["messages"][0]["content"];
        assert_eq!(blocks[0], blocks[1]["content"][0]);
        assert_eq!(blocks[0]["source"]["media_type"], "image/jpeg");
        assert_eq!(body["metadata"], image);
    }

    #[test]
    fn chat_image_is_resized_and_metadata_removed() {
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new(&mut bytes);
        encoder
            .set_exif_metadata(b"private metadata".to_vec())
            .unwrap();
        encoder
            .encode_image(&image::RgbImage::new(2048, 16))
            .unwrap();
        let uri = format!("DATA:IMAGE/JPEG;BASE64,{}", STANDARD.encode(bytes));
        let mut body = json!({"messages": [{"role":"user", "content":[
            {"type":"text", "text":uri}, {"type":"image_url", "image_url":{"url":uri, "detail":"high"}}
        ]}]});
        assert!(harden(&mut body, true, 32768).unwrap());
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["text"], uri);
        assert_eq!(content[1]["image_url"]["detail"], "high");
        let url = content[1]["image_url"]["url"].as_str().unwrap();
        let bytes = STANDARD
            .decode(url.strip_prefix("data:image/jpeg;base64,").unwrap())
            .unwrap();
        let mut decoder = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg)
            .into_decoder()
            .unwrap();
        assert_eq!(decoder.dimensions(), (1024, 8));
        assert!(decoder.exif_metadata().unwrap().is_none());
    }

    #[test]
    fn responses_output_images_preserve_transparency_and_leave_remote_urls_alone() {
        let gif = format!(
            "data:image/gif;base64,{}",
            fixture(ImageFormat::Gif, 8, 255)
        );
        let webp = format!(
            "data:image/webp;base64,{}",
            fixture(ImageFormat::WebP, 8, 128)
        );
        let remote = json!({"type":"input_image", "image_url":"https://example.invalid/image"});
        let mut body = json!({"input":[
            {"type":"function_call_output", "output":[{"type":"input_image", "image_url":gif}]},
            {"type":"custom_tool_call_output", "output":[{"type":"input_image", "image_url":webp}]},
            {"type":"message", "content":[remote]}
        ]});
        assert!(harden(&mut body, true, 128).unwrap());
        let inputs = &body["input"];
        assert!(
            inputs[0]["output"][0]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
        let url = inputs[1]["output"][0]["image_url"].as_str().unwrap();
        let bytes = STANDARD
            .decode(url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(
            image::load_from_memory(&bytes).unwrap().to_rgba8()[(0, 0)][3],
            128
        );
        assert_eq!(inputs[2]["content"][0], remote);
        let mut standalone = remote.clone();
        assert!(harden(&mut standalone, true, 1).unwrap());
        assert_eq!(standalone, remote);
    }

    #[test]
    fn over_budget_alpha_is_composited_onto_white() {
        let (mime, bytes) = encode_image(DynamicImage::new_rgba8(8, 8), 1).unwrap();
        assert_eq!(mime, "image/jpeg");
        let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(image[(0, 0)].0, [255, 255, 255]);
    }

    #[test]
    fn invalid_images_are_rejected_without_echoing_payloads() {
        for mut image in [
            json!({"type":"input_image", "image_url":"data:image/png,secret"}),
            json!({"type":"image_url", "image_url":{"url":"data:image/png;base64,secret!"}}),
            json!({"type":"image", "source":{"type":"base64", "media_type":"image/svg+xml", "data":"secret"}}),
            json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":STANDARD.encode("secret")}}),
            json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":STANDARD.encode(b"GIF89asecret")}}),
        ] {
            let error = harden(&mut image, true, 40_000_000)
                .unwrap_err()
                .to_string();
            assert!(!error.contains("secret"));
            assert!(!error.contains("too large") && !error.contains("exceeds"));
        }
        let image = fixture(ImageFormat::Png, 16, 255);
        assert!(
            harden_base64(&image, 255)
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
        let wide = fixture(ImageFormat::Png, MAX_SIDE + 1, 255);
        assert!(
            harden_base64(&wide, 40_000_000)
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
    }

    #[test]
    fn explicit_count_uses_ordinary_tokens_and_corrects_model_families() {
        let mut body = json!({"messages":[{"role":"user", "content":["hello", {"type":"image","source":{"data":"A"}}]}]});
        // Three framing tokens, five for the role, one for hello, and a fixed image reserve.
        assert_eq!(count_tokens(&body, "SONNET").unwrap(), 968);
        assert_eq!(count_tokens(&body, "Gemini").unwrap(), 1052);
        assert_eq!(count_tokens(&body, "gpt").unwrap(), 1152);
        body["messages"][0]["content"][1]["source"]["data"] = "A".repeat(100_000).into();
        assert_eq!(count_tokens(&body, "opus").unwrap(), 968);
        for (key, value) in [
            ("system", json!([{"type":"text", "text":"<|endoftext|>"}])),
            ("tools", json!([{"name":"read"}])),
            ("tool_choice", json!({"type":"auto"})),
            (
                "output_config",
                json!({"schema":{"description":"hello ".repeat(100)}}),
            ),
        ] {
            body[key] = value;
            assert!(count_tokens(&body, "haiku").unwrap() > 968);
            body[key] = Value::Null;
        }
        body["messages"][0]["content"][0] =
            format!("data:image/png;base64,{}", "abcdef".repeat(100)).into();
        assert!(count_tokens(&body, "opus").unwrap() > 1000);
    }

    #[test]
    fn documents_are_counted_only_for_bounded_shapes_even_inside_tool_results() {
        let estimate = |source: Value| {
            let body = json!({"messages":[{"role":"user","content":[{"type":"tool_result","content":[
                {"type":"document","source":source,"title":"title","context":"context"}
            ]}]}]});
            count_tokens(&body, "claude")
        };
        let text =
            estimate(json!({"type":"text","media_type":"text/plain","data":"hello"})).unwrap();
        assert_eq!(
            estimate(json!({"type":"content","content":"hello"})).unwrap(),
            text
        );
        let rich = json!({"type":"content","content":[
            {"type":"text","text":"hello","citations":[]},
            {"type":"image","source":{"type":"file","file_id":"abc"}},
            {"type":"image","source":{"type":"url","url":"https://example.invalid"}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"not decoded"}}
        ]});
        assert_eq!(estimate(rich).unwrap(), text + 2880);
        for source in [
            json!({"type":"url","url":"secret"}),
            json!({"type":"text","media_type":"application/pdf","data":"secret"}),
            json!({"type":"content","content":[{"type":"text","text":"hello","extra":"secret"}]}),
            json!({"type":"content","content":[{"type":"image","source":{"type":"file","file_id":"abc","extra":"secret"}}]}),
        ] {
            assert_eq!(estimate(source).unwrap_err().to_string(), DOCUMENT_ERROR);
        }
    }
}
