//! The files a shared doc references (sm#2865, appendix E4). The share host
//! serves a file only when the doc at the shared revision references it,
//! never because it sits in the doc's folder.
//!
//! References come from the doc's HTML (`src`, `href`, `srcset`, `poster`
//! and `data` attributes, and `url(…)` in `<style>` elements and `style`
//! attributes) and, one level deep, from the stylesheets it references
//! (`url(…)` and `@import`). Each resolves against the file it was found in.

use std::sync::OnceLock;

use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use regex::Regex;

use crate::owner_docs::validate_repo_path;

/// Every reference in a doc's HTML, as written.
pub(super) fn html_references(html: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(dom) = html5ever::parse_document(RcDom::default(), Default::default())
        .from_utf8()
        .read_from(&mut &html[..])
    else {
        return found;
    };
    walk(&dom.document, &mut found);
    found
}

fn walk(node: &Handle, found: &mut Vec<String>) {
    if let NodeData::Element {
        name,
        attrs,
        template_contents,
        ..
    } = &node.data
    {
        for attr in attrs.borrow().iter() {
            let value = attr.value.to_string();
            match attr.name.local.as_ref() {
                "src" | "href" | "poster" | "data" => found.push(value),
                "srcset" => found.extend(srcset_urls(&value)),
                "style" => found.extend(css_urls(&value)),
                _ => {}
            }
        }
        if name.local.as_ref() == "style" {
            let mut text = String::new();
            for child in node.children.borrow().iter() {
                if let NodeData::Text { contents } = &child.data {
                    text.push_str(&contents.borrow());
                }
            }
            found.extend(css_urls(&text));
        }
        if let Some(contents) = template_contents.borrow().as_ref() {
            walk(contents, found);
        }
    }
    for child in node.children.borrow().iter() {
        walk(child, found);
    }
}

/// The URL of each `srcset` candidate (`a.png 1x, b.png 2x`).
fn srcset_urls(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter_map(|candidate| candidate.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

fn without_comments(css: &str) -> std::borrow::Cow<'_, str> {
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    COMMENT
        .get_or_init(|| Regex::new(r"(?s)/\*.*?\*/").unwrap())
        .replace_all(css, "")
}

/// `url(…)` references in CSS.
fn css_urls(css: &str) -> Vec<String> {
    static URL: OnceLock<Regex> = OnceLock::new();
    let url = URL.get_or_init(|| {
        Regex::new(r#"(?i)url\(\s*(?:"([^"]*)"|'([^']*)'|([^)"'\s]*))\s*\)"#).unwrap()
    });
    url.captures_iter(&without_comments(css))
        .filter_map(|caps| caps.get(1).or(caps.get(2)).or(caps.get(3)))
        .map(|m| m.as_str().to_owned())
        .collect()
}

/// `url(…)` and `@import "…"` references inside a stylesheet.
pub(super) fn stylesheet_references(css: &str) -> Vec<String> {
    static IMPORT: OnceLock<Regex> = OnceLock::new();
    let import =
        IMPORT.get_or_init(|| Regex::new(r#"(?i)@import\s+(?:"([^"]*)"|'([^']*)')"#).unwrap());
    let mut found = css_urls(css);
    found.extend(
        import
            .captures_iter(&without_comments(css))
            .filter_map(|caps| caps.get(1).or(caps.get(2)))
            .map(|m| m.as_str().to_owned()),
    );
    found
}

/// The repo path a relative reference found in `base` (a repo path) names,
/// as the browser would request it: absolute URLs, root-relative and
/// `data:` URLs and bare fragments name nothing; the query and fragment are
/// dropped; percent-escapes are decoded per segment; a path that climbs out
/// of the repo names nothing.
pub(super) fn resolve_reference(base: &str, reference: &str) -> Option<String> {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    let reference = reference.trim();
    if reference.is_empty()
        || reference.starts_with('#')
        || reference.starts_with('/')
        || reference.starts_with('\\')
        || SCHEME
            .get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.\-]*:").unwrap())
            .is_match(reference)
    {
        return None;
    }
    let reference = reference.split(['?', '#']).next().unwrap_or_default();
    // Browsers read a backslash in an http(s) path as a slash.
    let reference = reference.replace('\\', "/");
    let mut segments: Vec<String> = base.split('/').map(str::to_owned).collect();
    segments.pop();
    let parts: Vec<&str> = reference.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        match *part {
            "." | "" if last => return None,
            "." | "" => {}
            ".." => {
                segments.pop()?;
            }
            raw => {
                let decoded = super::super::percent_decode_path_segment(raw)?;
                if decoded.contains('/') {
                    return None;
                }
                segments.push(decoded);
            }
        }
    }
    let path = segments.join("/");
    validate_repo_path(&path).ok()?;
    super::super::doc_file_content_type(&path)?;
    Some(path)
}

/// Whether a resolved repo path is a stylesheet whose own references count.
pub(super) fn is_stylesheet(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("css"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(base: &str, html: &str) -> Vec<String> {
        let mut paths: Vec<String> = html_references(html.as_bytes())
            .iter()
            .filter_map(|reference| resolve_reference(base, reference))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    #[test]
    fn spec_example_lists_the_linked_image_and_pdf_only() {
        let html = r#"<html><body><img src="a_files/chart.png">
            <a href="../specs/b.pdf">B</a><a href="other_memo.html">memo</a></body></html>"#;
        assert_eq!(
            resolved("docs/working/a.html", html),
            vec!["docs/specs/b.pdf", "docs/working/a_files/chart.png"]
        );
    }

    #[test]
    fn every_attribute_and_inline_style_counts() {
        let html = r#"<html><head>
            <link rel="stylesheet" href="site.css?v=2">
            <style>/* url(commented.png) */ body { background: url("bg.png") }</style>
            </head><body>
            <img srcset="small.png 1x, big.png 2x" src="img/x.png#frag">
            <video poster="poster.jpg"><source src="clip.mp4"></video>
            <object data="data.json"></object>
            <div style="background-image: url('div.webp')"></div>
            <svg><image href="svg.svg"/></svg>
            <template><img src="tpl.gif"></template>
            <script src="app.js"></script>
            </body></html>"#;
        assert_eq!(
            resolved("docs/a.html", html),
            vec![
                "docs/app.js",
                "docs/bg.png",
                "docs/big.png",
                "docs/clip.mp4",
                "docs/data.json",
                "docs/div.webp",
                "docs/img/x.png",
                "docs/poster.jpg",
                "docs/site.css",
                "docs/small.png",
                "docs/svg.svg",
                "docs/tpl.gif",
            ]
        );
    }

    #[test]
    fn absolute_data_fragment_and_escaping_references_name_nothing() {
        for reference in [
            "https://example.com/x.png",
            "//cdn.example.com/x.png",
            "/docs/x.png",
            "data:image/png;base64,AAAA",
            "#section",
            "mailto:a@example.com",
            "javascript:alert(1)",
            "../../../etc/passwd.txt",
            "..%2f..%2fx.png",
            "notes.html",
            "README.md",
            "dir/",
            "",
        ] {
            assert_eq!(
                resolve_reference("docs/working/a.html", reference),
                None,
                "{reference}"
            );
        }
    }

    #[test]
    fn references_resolve_like_a_browser() {
        assert_eq!(
            resolve_reference("docs/working/a.html", "./img/a%20b.png").as_deref(),
            Some("docs/working/img/a b.png")
        );
        assert_eq!(
            resolve_reference("docs/working/a.html", "../../top.png").as_deref(),
            Some("top.png")
        );
        assert_eq!(
            resolve_reference("a.html", "x/../y.png").as_deref(),
            Some("y.png")
        );
        assert_eq!(
            resolve_reference("docs/a.html", "img\\x.png").as_deref(),
            Some("docs/img/x.png")
        );
    }

    #[test]
    fn stylesheet_references_include_imports() {
        let css = r#"@import "base.css"; @import 'print.css' print;
            .a { background: url(chart.png) } /* url(no.png) */ .b { src: url( "font.woff2" ) }"#;
        let mut found = stylesheet_references(css);
        found.sort();
        assert_eq!(
            found,
            vec!["base.css", "chart.png", "font.woff2", "print.css"]
        );
        assert_eq!(
            resolve_reference("docs/working/a_files/site.css", "chart.png").as_deref(),
            Some("docs/working/a_files/chart.png")
        );
        assert!(is_stylesheet("docs/a.CSS"));
        assert!(!is_stylesheet("docs/a.png"));
    }
}
