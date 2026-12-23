use super::GitHubAsset;

pub(super) fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let (_, after) = url.split_once("/releases/tag/")?;
    let tag = after.split(['?', '#', '/']).next()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

pub(super) fn extract_release_notes_from_html(html: &str) -> Option<String> {
    let marker = "data-test-selector=\"body-content\"";
    let marker_pos = html.find(marker)?;
    let after_marker = &html[marker_pos..];
    let content_start = after_marker.find('>')? + 1;
    let body_slice = &after_marker[content_start..];

    // Find matching closing </div> accounting for nested <div> tags
    let mut depth: usize = 1;
    let mut idx: usize = 0;
    let bytes = body_slice.as_bytes();
    let mut end_pos = body_slice.len();
    while idx < bytes.len() {
        if bytes[idx] == b'<' {
            let rest = &body_slice[idx..];
            if rest.starts_with("<div")
                && rest
                    .as_bytes()
                    .get(4)
                    .map_or(false, |&b| b == b'>' || b.is_ascii_whitespace())
            {
                depth += 1;
                idx += 4;
                continue;
            } else if rest.starts_with("</div>") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end_pos = idx;
                    break;
                }
                idx += 6;
                continue;
            }
        }
        idx += 1;
    }

    let inner = &body_slice[..end_pos];
    let plain = html_fragment_to_plain_text(inner);
    if plain.is_empty() {
        None
    } else {
        Some(plain)
    }
}

fn html_fragment_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();

    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let tag = tag_buf
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match tag.as_str() {
                    "br" | "br/" | "/p" | "/h1" | "/h2" | "/h3" | "/h4" | "/li" | "/ul" | "/ol" => {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" => {
                        if !out.is_empty() && !out.ends_with("\n\n") {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push('\n');
                        }
                    }
                    "li" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("• ");
                    }
                    _ => {}
                }
            } else {
                tag_buf.push(ch);
            }
        } else {
            out.push(ch);
        }
    }

    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");

    // Normalize line whitespace and collapse excessive blank lines
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for raw_line in decoded.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    while lines.last().map_or(false, |l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

pub(super) fn parse_expanded_assets_html(html: &str) -> Vec<GitHubAsset> {
    let mut assets = Vec::new();
    let needle = "/releases/download/";
    let mut rest = html;
    while let Some(pos) = rest.find(needle) {
        let prefix_start = rest[..pos].rfind("href=\"").map(|i| i + 6);
        let after_needle = &rest[pos..];
        let end_quote = after_needle.find('"');
        if let (Some(start), Some(rel_end)) = (prefix_start, end_quote) {
            let href = rest[start..pos + rel_end].replace("&amp;", "&");
            let full_url = if href.starts_with("http://") || href.starts_with("https://") {
                href.clone()
            } else {
                format!("https://github.com{href}")
            };
            // Strip query/fragment before extracting the asset filename so links like
            // `.../VRCMuteHelper.zip?download=1` still resolve to `.zip`.
            let path_only = href.split(['?', '#']).next().unwrap_or("");
            if let Some(name) = path_only.rsplit('/').next().filter(|s| !s.is_empty()) {
                if !assets
                    .iter()
                    .any(|a: &GitHubAsset| a.browser_download_url == full_url)
                {
                    assets.push(GitHubAsset {
                        name: name.to_string(),
                        browser_download_url: full_url,
                        size: 0,
                    });
                }
            }
            rest = &rest[pos + rel_end..];
        } else {
            rest = &rest[pos + needle.len()..];
        }
    }
    assets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_release_url_and_expanded_assets_parser_work() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/tag/1.0.1"
            )
            .as_deref(),
            Some("1.0.1")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/tag/v1.2.3?foo=1"
            )
            .as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases"
            ),
            None
        );

        let sample_html = r#"
          <a href="/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1-win64.zip" rel="nofollow">
          <a href="/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1.exe?download=1&amp;ref=web#asset" rel="nofollow">
        "#;
        let assets = parse_expanded_assets_html(sample_html);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].name, "VRCMuteHelper-v1.0.1-win64.zip");
        assert_eq!(
            assets[0].browser_download_url,
            "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1-win64.zip"
        );
        assert_eq!(assets[1].name, "VRCMuteHelper-v1.0.1.exe");
        assert_eq!(
            assets[1].browser_download_url,
            "https://github.com/Remilia-Scarlet/VRCMuteHelper/releases/download/1.0.1/VRCMuteHelper-v1.0.1.exe?download=1&ref=web#asset"
        );

        let sample_page = r#"
          <div data-test-selector="body-content" class="markdown-body"><h2>更新内容</h2>
          <ul><li><strong>自动更新</strong>：支持代理 &amp; 一键覆盖</li></ul></div>
        "#;
        let notes = extract_release_notes_from_html(sample_page).expect("should extract notes");
        assert!(notes.contains("更新内容"));
        assert!(notes.contains("• 自动更新：支持代理 & 一键覆盖"));
    }
}
