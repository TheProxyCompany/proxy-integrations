//! Rich link cards for a standalone URL.
//!
//! Messages' own `send` command accepts only a file or text
//! (`Messages.sdef`, `ichtsend`), so AppleScript cannot hand Messages an
//! `LPLinkMetadata` payload and the recipient gets bare text. The sending side
//! can still produce a real card: `LPLinkView` renders the same card Messages
//! would draw, and the rendered image travels as an attachment.
//!
//! Rendering is opt in. Detection here is pure and always safe to run; the
//! renderer is only invoked when a caller asks for a card.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A card render can wait on the network, so it is bounded and shorter than a
/// person's patience for a send.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCard {
    pub url: String,
    pub title: Option<String>,
    pub image_path: PathBuf,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug)]
pub enum LinkCardError {
    /// The text is not a single bare URL, so there is no card to draw.
    NotAStandaloneLink,
    /// The renderer script is missing on this install.
    RendererUnavailable(String),
    RenderFailed(String),
    TimedOut,
}

impl std::fmt::Display for LinkCardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAStandaloneLink => {
                write!(f, "the message text is not a standalone link")
            }
            Self::RendererUnavailable(detail) => {
                write!(f, "the link card renderer is unavailable: {detail}")
            }
            Self::RenderFailed(detail) => {
                write!(f, "the link card could not be rendered: {detail}")
            }
            Self::TimedOut => write!(
                f,
                "the link card did not render within {}s",
                RENDER_TIMEOUT.as_secs()
            ),
        }
    }
}

/// Returns the URL when the whole message is exactly one http(s) link.
///
/// A link buried in a sentence has no standalone card to swap for, and
/// `messages_send` must not quietly rewrite a message a person already reviewed.
pub fn standalone_url(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.split_whitespace().count() != 1 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return None;
    }
    // A bare host or a scheme alone is not worth a card, and a trailing
    // fragment of punctuation is part of the sentence, not the URL.
    let candidate = trimmed.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'']);
    let rest = candidate
        .strip_prefix("https://")
        .or_else(|| candidate.strip_prefix("http://"))
        .or_else(|| candidate.strip_prefix("HTTPS://"))
        .or_else(|| candidate.strip_prefix("HTTP://"))?;
    // Reject credentials or whitespace smuggled into the authority.
    if rest.is_empty() || rest.contains('@') || rest.contains(' ') {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if !host.contains('.') || host.starts_with('.') || host.ends_with('.') {
        return None;
    }
    Some(candidate.to_string())
}

/// Renders the card for `url` into `output_dir` by running the bundled Swift
/// renderer. The renderer is the only part of this path that needs macOS and
/// network access, so it is isolated behind one bounded child process.
pub fn render_card(url: &str, output_dir: &Path) -> Result<LinkCard, LinkCardError> {
    if standalone_url(url).as_deref() != Some(url) {
        return Err(LinkCardError::NotAStandaloneLink);
    }
    let script = renderer_script()?;
    std::fs::create_dir_all(output_dir).map_err(|error| {
        LinkCardError::RenderFailed(format!("could not create the card directory: {error}"))
    })?;
    let image_path = output_dir.join(format!("link-card-{}.png", uuid::Uuid::new_v4()));
    let child = Command::new("/usr/bin/swift")
        .arg(&script)
        .arg(url)
        .arg(&image_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| LinkCardError::RendererUnavailable(error.to_string()))?;
    let output = wait_bounded(child)?;
    if !image_path.is_file() {
        return Err(LinkCardError::RenderFailed(if output.trim().is_empty() {
            "the renderer produced no image".to_string()
        } else {
            output.trim().to_string()
        }));
    }
    let (width, height) = png_size(&image_path).ok_or_else(|| {
        LinkCardError::RenderFailed("the rendered card was not a readable PNG".to_string())
    })?;
    Ok(LinkCard {
        url: url.to_string(),
        title: title_from_output(&output),
        image_path,
        width,
        height,
    })
}

fn renderer_script() -> Result<PathBuf, LinkCardError> {
    if let Some(path) = std::env::var_os("PROXY_LINK_CARD_SCRIPT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(LinkCardError::RendererUnavailable(format!(
            "PROXY_LINK_CARD_SCRIPT names {} which is not a file",
            path.display()
        )));
    }
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/link-card.swift");
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(LinkCardError::RendererUnavailable(
        "scripts/link-card.swift is missing from this install".to_string(),
    ))
}

fn wait_bounded(mut child: std::process::Child) -> Result<String, LinkCardError> {
    let deadline = Instant::now() + RENDER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = read_output(&mut child);
                if status.success() {
                    return Ok(output);
                }
                return Err(LinkCardError::RenderFailed(if output.trim().is_empty() {
                    "the renderer exited with an error".to_string()
                } else {
                    output.trim().to_string()
                }));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LinkCardError::TimedOut);
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(error) => return Err(LinkCardError::RenderFailed(error.to_string())),
        }
    }
}

fn read_output(child: &mut std::process::Child) -> String {
    use std::io::Read;
    let mut text = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut text);
    }
    if let Some(mut stderr) = child.stderr.take() {
        let mut detail = String::new();
        let _ = stderr.read_to_string(&mut detail);
        if !detail.trim().is_empty() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&detail);
        }
    }
    text
}

fn title_from_output(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.strip_prefix("title=")
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "<nil>")
            .map(str::to_string)
    })
}

/// Reads width and height straight from the PNG header, so the receipt reports
/// the real image rather than what the renderer claimed.
fn png_size(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut header = [0u8; 24];
    let mut file = std::fs::File::open(path).ok()?;
    file.read_exact(&mut header).ok()?;
    if &header[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let width = u32::from_be_bytes(header[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(header[20..24].try_into().ok()?);
    Some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standalone_link_is_detected() {
        for url in [
            "https://theproxycompany.com",
            "http://example.test/a/b?c=d",
            "https://open.spotify.com/socialsession/5AE4FPbc55fuVbI3tm5ul",
            "  https://proxy.ing/page  ",
        ] {
            assert!(standalone_url(url).is_some(), "{url}");
        }
    }

    #[test]
    fn a_link_inside_a_sentence_is_not_a_standalone_card() {
        for text in [
            "Lord Bottleneck XVII walk is up: https://theproxycompany.com/x",
            "see https://example.test and https://example.test/b",
            "https://",
            "https://example",
            "no link here",
            "",
        ] {
            assert!(standalone_url(text).is_none(), "{text}");
        }
    }

    #[test]
    fn trailing_sentence_punctuation_is_not_part_of_the_url() {
        assert_eq!(
            standalone_url("https://example.test/page.").as_deref(),
            Some("https://example.test/page")
        );
    }

    #[test]
    fn a_non_http_scheme_is_never_a_card() {
        for text in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.test",
        ] {
            assert!(standalone_url(text).is_none(), "{text}");
        }
    }

    #[test]
    fn rendering_rejects_a_url_that_is_not_standalone() {
        assert!(matches!(
            render_card("not a url", Path::new("/tmp")),
            Err(LinkCardError::NotAStandaloneLink)
        ));
    }

    #[test]
    fn png_size_reads_real_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("card.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&420u32.to_be_bytes());
        bytes.extend_from_slice(&90u32.to_be_bytes());
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(png_size(&path), Some((420, 90)));
    }

    #[test]
    fn a_non_png_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("card.png");
        std::fs::write(&path, b"not a png at all").unwrap();
        assert_eq!(png_size(&path), None);
    }
}
