//! `POST /docs/convert` — turn a local PDF, image, or office file into
//! structured text with Docling.
//!
//! The default engine is IBM's Granite Docling V2 500M vision-language model,
//! run locally through MLX. It reads each page as an image, so it recovers
//! what text extraction loses: formulas come back as LaTeX, tables as tables,
//! and multi-column pages in reading order. Measured on a mathematical text,
//! the standard (non-VLM) pipeline emitted `<!-- formula-not-decoded -->` for
//! every display formula; Granite returned them all as correct LaTeX, and was
//! faster on an M4 (~25 s vs ~35 s for five pages, model load included).
//!
//! The work is delegated to the `docling` CLI (`uv tool install
//! 'docling[vlm]'`) rather than embedded: it is a Python stack with its own
//! model management, and the CLI is its stable surface.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};

use crate::{error::SidecarError, events::ActivityKind, logger, routes::exec, AppState};

const DOCLING: &str = "docling";
const DEFAULT_TIMEOUT_SECS: u64 = 600;
const MAX_TIMEOUT_SECS: u64 = 3600;
/// Keep the tail of docling's stderr in an error — the cause is at the end,
/// after the progress bars.
const STDERR_TAIL_BYTES: usize = 2000;

/// Which model reads the pages. One field rather than a pipeline + model pair,
/// so "standard pipeline with a VLM model" cannot be requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum Engine {
    /// Granite Docling V2 500M — fast, nearly as accurate as 2B.
    #[default]
    #[serde(rename = "granite-500m")]
    Granite500m,
    /// Granite Docling V2 2B — most accurate, slower.
    #[serde(rename = "granite-2b")]
    Granite2b,
    /// Docling's classic layout + OCR + table pipeline, no VLM. Formulas are
    /// not decoded.
    #[serde(rename = "standard")]
    Standard,
}

impl Engine {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Granite500m => &[
                "--pipeline",
                "vlm",
                "--vlm-model",
                "granite_docling_v2_500m",
            ],
            Self::Granite2b => &["--pipeline", "vlm", "--vlm-model", "granite_docling_v2_2b"],
            Self::Standard => &["--pipeline", "standard"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutFormat {
    #[default]
    Md,
    Json,
    Html,
    Text,
    Doctags,
}

impl OutFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Json => "json",
            Self::Html => "html",
            Self::Text => "text",
            Self::Doctags => "doctags",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Json => "json",
            Self::Html => "html",
            Self::Text => "txt",
            Self::Doctags => "doctags",
        }
    }
}

/// How pictures in the document are emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Images {
    /// `<!-- image -->` markers. The default: base64 images cost a reader
    /// tokens and carry nothing a text consumer can use.
    #[default]
    Placeholder,
    Embedded,
}

impl Images {
    fn as_str(self) -> &'static str {
        match self {
            Self::Placeholder => "placeholder",
            Self::Embedded => "embedded",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ConvertRequest {
    /// Absolute path to the input file (PDF, image, DOCX, PPTX, …).
    pub path: String,
    #[serde(default)]
    pub format: OutFormat,
    #[serde(default)]
    pub engine: Engine,
    /// 1-based page range, `"5"` or `"5-12"`. Omit for the whole document.
    pub pages: Option<String>,
    #[serde(default)]
    pub images: Images,
    /// Default 600, capped at 3600.
    pub timeout_secs: Option<u64>,
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ConvertResponse {
    pub path: String,
    pub format: OutFormat,
    pub engine: Engine,
    pub pages: Option<String>,
    pub content: String,
    pub bytes: usize,
    pub elapsed_ms: u128,
}

/// `POST /docs/convert`
pub async fn convert(
    State(state): State<AppState>,
    Json(req): Json<ConvertRequest>,
) -> Result<Json<ConvertResponse>, SidecarError> {
    let input = validate_path(&req.path)?;
    if let Some(p) = &req.pages {
        validate_pages(p)?;
    }
    let timeout_secs = req
        .timeout_secs
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    let out = std::env::temp_dir().join(format!(
        "docling-{}.{}",
        uuid::Uuid::new_v4(),
        req.format.extension()
    ));
    let args = build_args(&req, &input, &out);

    let session = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let activity =
        state
            .events
            .start_for_session(ActivityKind::Docs, DOCLING, &args, None, session);
    logger::log_request("POST", "/docs/convert", DOCLING, &args, None);
    let started = Instant::now();

    let result = run(&args, &out, timeout_secs, state.config.verbose).await;
    // The output file is ours alone; remove it whatever happened.
    let _ = tokio::fs::remove_file(&out).await;

    let elapsed_ms = started.elapsed().as_millis();
    logger::log_completion(
        "/docs/convert",
        Some(if result.is_ok() { 0 } else { 1 }),
        elapsed_ms,
    );
    match &result {
        Ok(_) => state.events.finish(activity, Some(0), None),
        Err(e) => state.events.finish(activity, None, Some(e.to_string())),
    }

    let content = result?;
    Ok(Json(ConvertResponse {
        path: req.path,
        format: req.format,
        engine: req.engine,
        pages: req.pages,
        bytes: content.len(),
        content,
        elapsed_ms,
    }))
}

async fn run(
    args: &[String],
    out: &Path,
    timeout_secs: u64,
    verbose: bool,
) -> Result<String, SidecarError> {
    let resp = exec::run_command(DOCLING, args, None, timeout_secs, &[], verbose)
        .await
        .map_err(|e| match e {
            SidecarError::CommandNotFound(_) => SidecarError::Conversion(
                "docling is not installed — run: uv tool install 'docling[vlm]'".into(),
            ),
            other => other,
        })?;

    // docling can exit 0 having written nothing (e.g. an unsupported input),
    // so the output file, not the exit code, is the proof of success.
    match tokio::fs::read_to_string(out).await {
        Ok(content) if resp.exit_code == 0 => Ok(content),
        Ok(_) | Err(_) => Err(SidecarError::Conversion(format!(
            "docling exited {} without output: {}",
            resp.exit_code,
            tail(&resp.stderr, STDERR_TAIL_BYTES).trim()
        ))),
    }
}

fn build_args(req: &ConvertRequest, input: &Path, out: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec!["convert".into(), input.to_string_lossy().into_owned()];
    args.extend(req.engine.args().iter().map(|s| (*s).to_string()));
    args.extend([
        "--to".into(),
        req.format.as_str().into(),
        "--image-export-mode".into(),
        req.images.as_str().into(),
        "--output-file".into(),
        out.to_string_lossy().into_owned(),
        "--quiet".into(),
    ]);
    if let Some(p) = &req.pages {
        args.extend(["--page-range".into(), p.clone()]);
    }
    args
}

fn validate_path(path: &str) -> Result<PathBuf, SidecarError> {
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        return Err(SidecarError::InvalidRequest(format!(
            "path must be absolute: {path}"
        )));
    }
    if !p.is_file() {
        return Err(SidecarError::InvalidRequest(format!(
            "no such file: {path}"
        )));
    }
    Ok(p)
}

/// `N` or `N-M`, 1-based, N ≤ M. Checked here so a typo is a 400 naming the
/// field, not a docling stack trace.
fn validate_pages(pages: &str) -> Result<(), SidecarError> {
    let bad = || {
        SidecarError::InvalidRequest(format!(
            "pages must be \"N\" or \"N-M\" (1-based), got {pages:?}"
        ))
    };
    let parse = |s: &str| s.trim().parse::<u32>().ok().filter(|n| *n >= 1);
    match pages.split_once('-') {
        None => parse(pages).map(|_| ()).ok_or_else(bad),
        Some((a, b)) => match (parse(a), parse(b)) {
            (Some(a), Some(b)) if a <= b => Ok(()),
            _ => Err(bad()),
        },
    }
}

fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(json: &str) -> ConvertRequest {
        serde_json::from_str(json).expect("valid request json")
    }

    #[test]
    fn defaults_are_granite_500m_markdown_placeholder() {
        let r = req(r#"{"path":"/x.pdf"}"#);
        assert_eq!(r.engine, Engine::Granite500m);
        assert_eq!(r.format, OutFormat::Md);
        assert_eq!(r.images, Images::Placeholder);
    }

    #[test]
    fn engine_names_are_stable() {
        assert_eq!(
            req(r#"{"path":"/x","engine":"granite-2b"}"#).engine,
            Engine::Granite2b
        );
        assert_eq!(
            req(r#"{"path":"/x","engine":"standard"}"#).engine,
            Engine::Standard
        );
        assert!(serde_json::from_str::<ConvertRequest>(r#"{"path":"/x","engine":"gpt"}"#).is_err());
    }

    #[test]
    fn args_carry_engine_format_and_pages() {
        let r = req(r#"{"path":"/in.pdf","format":"json","pages":"3-4"}"#);
        let args = build_args(&r, Path::new("/in.pdf"), Path::new("/tmp/o.json"));
        let joined = args.join(" ");
        assert!(joined
            .starts_with("convert /in.pdf --pipeline vlm --vlm-model granite_docling_v2_500m"));
        assert!(joined.contains("--to json"));
        assert!(joined.contains("--image-export-mode placeholder"));
        assert!(joined.contains("--output-file /tmp/o.json"));
        assert!(joined.ends_with("--page-range 3-4"));
    }

    #[test]
    fn standard_engine_does_not_name_a_vlm() {
        let r = req(r#"{"path":"/in.pdf","engine":"standard"}"#);
        let args = build_args(&r, Path::new("/in.pdf"), Path::new("/o.md"));
        assert!(!args.iter().any(|a| a == "--vlm-model"));
    }

    #[test]
    fn page_ranges() {
        for ok in ["1", "5-12", "7-7"] {
            assert!(validate_pages(ok).is_ok(), "{ok}");
        }
        for bad in ["", "0", "3-1", "a-b", "1-", "-2", "1-2-3", "1,2"] {
            assert!(validate_pages(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative_or_missing_paths_are_rejected() {
        assert!(validate_path("doc.pdf").is_err());
        assert!(validate_path("/definitely/not/here.pdf").is_err());
    }

    #[test]
    fn tail_respects_char_boundaries() {
        let s = "ééééé";
        let t = tail(s, 3);
        assert!(t.len() <= 3 && s.ends_with(t));
    }
}
