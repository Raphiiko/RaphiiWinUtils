//! Replaces links on the clipboard with versions that embed properly in chats.

use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use crate::{config::ClipboardConfig, logger::Logger, win::clipboard::ClipboardListener};

/// Name, pattern and replacement. No replacement matches a pattern, so a patched text stays as is.
static RULES: LazyLock<Vec<(&str, Regex, &str)>> = LazyLock::new(|| {
    [
        (
            "x-status",
            r"x\.com/([A-Za-z0-9_]{1,15})/status",
            "https://fixvx.com/$1/status",
        ),
        (
            "twitter-status",
            r"twitter\.com/([A-Za-z0-9_]{1,15})/status",
            "https://fixvx.com/$1/status",
        ),
        (
            "tiktok-profile-video",
            r"(?:www\.)?tiktok\.com/@([^/\s]+)/video",
            "https://www.tnktok.com/@$1/video",
        ),
        (
            "tiktok-shortlink",
            r"vm\.tiktok\.com/([A-Za-z0-9_.-]+)",
            "https://vm.tnktok.com/$1",
        ),
        (
            "pixiv-artwork",
            r"(?:www\.)?pixiv\.net/(?:[a-z]{2}/)?artworks/([0-9]+)",
            "https://www.phixiv.net/en/artworks/$1",
        ),
        ("bluesky", r"bsky\.app/([^\s]+)", "https://bskx.app/$1"),
        (
            "reddit",
            r"(?:(?:www|old|new)\.)?reddit\.com/([^\s]+)",
            "https://rxddit.com/$1",
        ),
        (
            "instagram-post",
            r"(?:www\.)?instagram\.com/((?:p|reel|tv)/[^\s]+)",
            "https://kkinstagram.com/$1",
        ),
    ]
    .map(|(name, link, replacement)| {
        let pattern = format!(r"(?-u:\b)https?://{link}");
        (
            name,
            Regex::new(&pattern).expect("valid pattern"),
            replacement,
        )
    })
    .into()
});

/// The text with its links replaced, and the rules that did it. `None` when nothing matched.
fn patch_links(text: &str) -> Option<(String, Vec<&'static str>)> {
    let mut patched = text.to_owned();
    let mut applied = Vec::new();
    for (name, pattern, replacement) in RULES.iter() {
        if pattern.is_match(&patched) {
            patched = pattern.replace_all(&patched, *replacement).into_owned();
            applied.push(*name);
        }
    }
    (!applied.is_empty()).then_some((patched, applied))
}

/// Stops on drop.
pub struct ClipboardService {
    _listener: Option<ClipboardListener>,
}

impl ClipboardService {
    pub fn start(config: ClipboardConfig, log: &Logger) -> Result<Self> {
        let log = log.child("clipboard");
        if !config.enabled {
            log.info("Clipboard automations disabled", Value::Null);
            return Ok(Self { _listener: None });
        }
        let listener = ClipboardListener::start(config.debounce_ms, &log.clone(), move |text| {
            let (patched, rules) = patch_links(text)?;
            log.info("Updating clipboard links", json!({"rules": rules}));
            Some(patched)
        })?;
        Ok(Self {
            _listener: Some(listener),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_links() {
        for (input, expected) in [
            (
                "https://x.com/Raphiiko/status/123",
                "https://fixvx.com/Raphiiko/status/123",
            ),
            (
                "https://twitter.com/Raphiiko/status/123",
                "https://fixvx.com/Raphiiko/status/123",
            ),
            (
                "https://www.tiktok.com/@raphii/video/123",
                "https://www.tnktok.com/@raphii/video/123",
            ),
            (
                "https://vm.tiktok.com/ZM123abc/",
                "https://vm.tnktok.com/ZM123abc/",
            ),
            (
                "https://www.pixiv.net/en/artworks/123456",
                "https://www.phixiv.net/en/artworks/123456",
            ),
            (
                "https://bsky.app/profile/example.com/post/abc",
                "https://bskx.app/profile/example.com/post/abc",
            ),
            (
                "https://www.reddit.com/r/test/comments/abc/title/",
                "https://rxddit.com/r/test/comments/abc/title/",
            ),
            (
                "https://www.instagram.com/reel/ABC123/?igsh=foo",
                "https://kkinstagram.com/reel/ABC123/?igsh=foo",
            ),
        ] {
            let (patched, _) = patch_links(input).unwrap();
            assert_eq!(patched, expected);
            assert_eq!(patch_links(&patched), None, "patched text must be stable");
        }
    }

    #[test]
    fn rewrites_every_link_in_a_text() {
        assert_eq!(
            patch_links("a http://x.com/a/status/1 b https://x.com/b/status/2 https://old.reddit.com/r/c"),
            Some((
                "a https://fixvx.com/a/status/1 b https://fixvx.com/b/status/2 https://rxddit.com/r/c"
                    .into(),
                vec!["x-status", "reddit"]
            ))
        );
    }

    #[test]
    fn leaves_unrelated_text_alone() {
        for text in [
            "no links here",
            "https://x.com/home",
            "https://www.reddit.com",
        ] {
            assert_eq!(patch_links(text), None);
        }
    }
}
