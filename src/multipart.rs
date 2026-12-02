//! Streaming-safe, byte-preserving multipart/form-data parser and model field rewriter.
use crate::config::Result;
use serde_json::{Map, Value, json};

pub struct MultipartResult {
    pub body: Vec<u8>,
    pub summary: Value,
}

#[derive(Clone, Debug)]
pub struct MultipartPart {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

pub fn extract_boundary(content_type: &str) -> Option<String> {
    let mut parts = content_type.split(';');
    let mime = parts.next()?.trim().to_ascii_lowercase();
    if mime != "multipart/form-data" {
        return None;
    }
    for param in parts {
        let param = param.trim();
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let v = v.trim();
        let unquoted = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
            &v[1..v.len() - 1]
        } else {
            v
        };
        if !unquoted.is_empty()
            && unquoted.len() <= 70
            && unquoted.bytes().all(|b| b.is_ascii_graphic())
        {
            return Some(unquoted.to_string());
        }
        return None;
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| from + i)
}

fn line_end_after(raw: &[u8], pos: usize) -> Option<(&'static [u8], usize)> {
    if raw.get(pos..pos + 2) == Some(b"\r\n") {
        Some((b"\r\n", pos + 2))
    } else if raw.get(pos) == Some(&b'\n') {
        Some((b"\n", pos + 1))
    } else {
        None
    }
}

fn find_next_boundary(raw: &[u8], dash_boundary: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut cursor = from;
    while let Some(pos) = find_bytes(raw, dash_boundary, cursor) {
        let after = pos + dash_boundary.len();
        let valid_prefix =
            pos == 0 || (pos >= 2 && &raw[pos - 2..pos] == b"\r\n") || raw[pos - 1] == b'\n';
        let valid_suffix = raw.get(after..after + 2) == Some(b"--")
            || raw.get(after..after + 2) == Some(b"\r\n")
            || raw.get(after) == Some(&b'\n');
        if valid_prefix && valid_suffix {
            let body_end = if pos == 0 {
                0
            } else if pos >= 2 && &raw[pos - 2..pos] == b"\r\n" {
                pos - 2
            } else {
                pos - 1
            };
            return Some((body_end, pos));
        }
        cursor = pos + 1;
    }
    None
}

fn find_header_sep(part: &[u8]) -> Option<(usize, usize)> {
    let crlf = find_bytes(part, b"\r\n\r\n", 0);
    let lf = find_bytes(part, b"\n\n", 0);
    match (crlf, lf) {
        (Some(a), Some(b)) => {
            if a < b {
                Some((a, 4))
            } else {
                Some((b, 2))
            }
        }
        (Some(a), None) => Some((a, 4)),
        (None, Some(b)) => Some((b, 2)),
        (None, None) => None,
    }
}

fn parse_disposition_param(headers: &str, key: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((hname, hval)) = line.split_once(':') else {
            continue;
        };
        if !hname.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        for seg in hval.split(';').skip(1) {
            let seg = seg.trim();
            let Some((pk, pv)) = seg.split_once('=') else {
                continue;
            };
            if pk.trim().eq_ignore_ascii_case(key) {
                let pv = pv.trim();
                let val = if pv.len() >= 2 && pv.starts_with('"') && pv.ends_with('"') {
                    &pv[1..pv.len() - 1]
                } else {
                    pv
                };
                return Some(val.to_string());
            }
        }
    }
    None
}

fn process<F>(raw: &[u8], boundary: &str, mut rewrite: Option<F>) -> Result<MultipartResult>
where
    F: FnMut(&str) -> Result<String>,
{
    let dash_boundary = format!("--{boundary}").into_bytes();
    let Some((_, first_start)) = find_next_boundary(raw, &dash_boundary, 0) else {
        return Err("INVALID_MULTIPART".into());
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut cursor = first_start;
    let mut fields = Map::new();
    let mut files = Vec::new();
    let mut last_copied = 0usize;

    loop {
        let after_boundary = cursor + dash_boundary.len();
        if raw.get(after_boundary..after_boundary + 2) == Some(b"--") {
            out.extend_from_slice(&raw[last_copied..]);
            break;
        }
        let Some((_, part_start)) = line_end_after(raw, after_boundary) else {
            return Err("INVALID_MULTIPART".into());
        };
        let Some((part_end, next_boundary)) = find_next_boundary(raw, &dash_boundary, part_start)
        else {
            return Err("INVALID_MULTIPART".into());
        };
        let part = &raw[part_start..part_end];
        let Some((sep_idx, sep_len)) = find_header_sep(part) else {
            return Err("INVALID_MULTIPART".into());
        };
        let headers = String::from_utf8_lossy(&part[..sep_idx]);
        let payload_start = part_start + sep_idx + sep_len;
        let payload = &raw[payload_start..part_end];

        let field_name = parse_disposition_param(&headers, "name").unwrap_or_default();
        let filename = parse_disposition_param(&headers, "filename");

        if let Some(fname) = filename {
            files.push(json!({
                "name": field_name,
                "filename": fname,
                "bytes": payload.len()
            }));
        } else if field_name == "model" {
            let orig = std::str::from_utf8(payload)
                .map_err(|_| "INVALID_MULTIPART")?
                .trim();
            let final_model = if let Some(ref mut f) = rewrite {
                let rewritten = f(orig)?;
                out.extend_from_slice(&raw[last_copied..payload_start]);
                out.extend_from_slice(rewritten.as_bytes());
                last_copied = part_end;
                rewritten
            } else {
                orig.to_string()
            };
            fields.insert("model".into(), json!(final_model));
        } else if !field_name.is_empty() {
            let val = if payload.len() <= 1024 {
                match std::str::from_utf8(payload) {
                    Ok(s) => json!(s),
                    Err(_) => json!(format!("[BINARY len={}]", payload.len())),
                }
            } else {
                json!(format!("[OMITTED_FIELD len={}]", payload.len()))
            };
            fields.insert(field_name, val);
        }

        cursor = next_boundary;
    }

    Ok(MultipartResult {
        body: if rewrite.is_some() { out } else { raw.to_vec() },
        summary: json!({
            "multipart": true,
            "fields": fields,
            "files": files
        }),
    })
}

pub fn rewrite_model<F>(raw: &[u8], boundary: &str, rewrite: F) -> Result<MultipartResult>
where
    F: FnOnce(&str) -> Result<String>,
{
    let mut once = Some(rewrite);
    let mut called = false;
    process(
        raw,
        boundary,
        Some(|orig: &str| {
            if called {
                return Err("DUPLICATE_MODEL_FIELD".into());
            }
            called = true;
            once.take().unwrap()(orig)
        }),
    )
}

pub fn summarize(raw: &[u8], boundary: &str) -> Value {
    let dummy: Option<fn(&str) -> Result<String>> = None;
    match process(raw, boundary, dummy) {
        Ok(res) => res.summary,
        Err(_) => json!({"multipart": true, "bytes": raw.len()}),
    }
}

pub fn extract_parts(raw: &[u8], boundary: &str) -> Result<Vec<MultipartPart>> {
    let dash_boundary = format!("--{boundary}").into_bytes();
    let Some((_, mut cursor)) = find_next_boundary(raw, &dash_boundary, 0) else {
        return Err("INVALID_MULTIPART".into());
    };
    let mut parts = Vec::new();
    loop {
        let after_boundary = cursor + dash_boundary.len();
        if raw.get(after_boundary..after_boundary + 2) == Some(b"--") {
            break;
        }
        let Some((_, part_start)) = line_end_after(raw, after_boundary) else {
            return Err("INVALID_MULTIPART".into());
        };
        let Some((part_end, next_boundary)) = find_next_boundary(raw, &dash_boundary, part_start)
        else {
            return Err("INVALID_MULTIPART".into());
        };
        let part = &raw[part_start..part_end];
        let Some((sep_idx, sep_len)) = find_header_sep(part) else {
            return Err("INVALID_MULTIPART".into());
        };
        let headers = String::from_utf8_lossy(&part[..sep_idx]);
        let name = parse_disposition_param(&headers, "name").unwrap_or_default();
        let filename = parse_disposition_param(&headers, "filename");
        let content_type = headers.lines().find_map(|line| {
            let (hk, hv) = line.split_once(':')?;
            hk.trim()
                .eq_ignore_ascii_case("content-type")
                .then(|| hv.trim().to_string())
        });
        let data = raw[part_start + sep_idx + sep_len..part_end].to_vec();
        parts.push(MultipartPart {
            name,
            filename,
            content_type,
            data,
        });
        cursor = next_boundary;
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_quoted_and_unquoted_boundaries() {
        assert_eq!(
            extract_boundary("multipart/form-data; boundary=----WebKitFormBoundary123"),
            Some("----WebKitFormBoundary123".into())
        );
        assert_eq!(
            extract_boundary("Multipart/Form-Data; charset=utf-8; Boundary=\"abc_123\""),
            Some("abc_123".into())
        );
        assert_eq!(extract_boundary("application/json"), None);
        assert_eq!(extract_boundary("multipart/form-data"), None);
    }

    #[test]
    fn rewrites_model_while_preserving_binary_files_and_crlf_byte_for_byte() {
        let bin_a: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xFF];
        let bin_b: Vec<u8> = vec![0x00, 0x01, 0x02, 0xFE, 0xFF, 0x0D, 0x0A, 0x7F];
        let b = "----TestBoundary";
        let mut raw = Vec::new();
        raw.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nopenai/gpt-image-2\r\n").as_bytes());
        raw.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake green\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        raw.extend_from_slice(&bin_a);
        raw.extend_from_slice(format!("\r\n--{b}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"b.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        raw.extend_from_slice(&bin_b);
        raw.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());

        let res = rewrite_model(&raw, b, |m| {
            assert_eq!(m, "openai/gpt-image-2");
            Ok("gpt-image-2".into())
        })
        .unwrap();

        assert_eq!(res.summary["fields"]["model"], "gpt-image-2");
        assert_eq!(res.summary["fields"]["prompt"], "make green");
        assert_eq!(res.summary["files"].as_array().unwrap().len(), 2);
        assert_eq!(res.summary["files"][0]["bytes"], bin_a.len());
        assert_eq!(res.summary["files"][1]["bytes"], bin_b.len());

        let mut expected = Vec::new();
        expected.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n"
            )
            .as_bytes(),
        );
        expected.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake green\r\n"
            )
            .as_bytes(),
        );
        expected.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        expected.extend_from_slice(&bin_a);
        expected.extend_from_slice(format!("\r\n--{b}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"b.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        expected.extend_from_slice(&bin_b);
        expected.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        assert_eq!(res.body, expected);
    }

    #[test]
    fn supports_lf_line_endings_and_summarize() {
        let b = "lfboundary";
        let raw = format!(
            "--{b}\nContent-Disposition: form-data; name=\"purpose\"\n\nbatch\n--{b}\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\n\n{{\"a\":1}}\n--{b}--\n"
        );
        let summary = summarize(raw.as_bytes(), b);
        assert_eq!(summary["fields"]["purpose"], "batch");
        assert_eq!(summary["files"][0]["filename"], "in.jsonl");
        assert_eq!(summary["files"][0]["bytes"], 7);

        let parts = extract_parts(raw.as_bytes(), b).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "purpose");
        assert_eq!(parts[0].data, b"batch");
        assert_eq!(parts[1].filename.as_deref(), Some("in.jsonl"));
        assert_eq!(parts[1].data, br#"{"a":1}"#);
    }
}
