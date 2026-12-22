//! Turns what people write into an email: simple Markdown to HTML, plus a plain text version.

use crate::config::Config;
use maud::{html, Markup, PreEscaped, DOCTYPE};
use pulldown_cmark::{html::push_html, Event, Parser, Tag, TagEnd};

/// Only addresses that make sense in an email.
fn is_safe(address: &str) -> bool {
    let address = address.to_ascii_lowercase();
    ["https://", "http://", "mailto:", "tel:"].iter().any(|start| address.starts_with(start))
}

fn body_html(body: &str) -> String {
    let mut dropped = false;
    // Links can't be nested, so one flag is enough to drop the matching end.
    let events = Parser::new(body).filter_map(|event| match event {
        Event::Html(text) | Event::InlineHtml(text) => Some(Event::Text(text)),
        Event::Start(Tag::Link { ref dest_url, .. }) if !is_safe(dest_url) => { dropped = true; None }
        Event::End(TagEnd::Link) if std::mem::take(&mut dropped) => None,
        // The address of a picture is emptied, so only its description stays.
        Event::Start(Tag::Image { link_type, dest_url, title, id }) => {
            let dest_url = if is_safe(&dest_url) { dest_url } else { "".into() };
            Some(Event::Start(Tag::Image { link_type, dest_url, title, id }))
        }
        Event::SoftBreak => Some(Event::HardBreak),
        other => Some(other),
    });
    let mut out = String::new();
    push_html(&mut out, events);
    out
}

/// Puts a name into "{name}" or "{name|friend}". The part after | is for people without one.
fn fill(text: &str, name: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{name") {
        out += &rest[..start];
        let after = &rest[start + 5..];
        let end = after.find('}').filter(|end| *end == 0 || after.starts_with('|'));
        let Some(end) = end else { out += "{name"; rest = after; continue };
        out += if name.is_empty() { after[..end].trim_start_matches('|') } else { name };
        rest = &after[end + 1..];
    }
    out + rest
}

/// The frame around every email. Colours come from `client.toml`.
pub fn frame(config: &Config, content: Markup, footer: Markup) -> String {
    let primary = &config.colors.primary;
    let style = format!(
        "body{{margin:0;padding:24px 12px;background:#f3f4f6;color:#1f2937;font:16px/1.6 Arial,Helvetica,sans-serif}}\
         .card{{max-width:600px;margin:0 auto;background:#fff;border-radius:10px;padding:28px 32px}}\
         .from{{font-weight:bold;margin:0 0 20px}}h1{{font-size:26px;line-height:1.25}}h2{{font-size:20px}}\
         img{{max-width:100%;height:auto;border-radius:6px}}a{{color:{primary}}}\
         strong>a,.button{{display:inline-block;padding:12px 20px;border-radius:8px;background:{primary};color:{} !important;text-decoration:none}}\
         .foot{{max-width:600px;margin:16px auto 0;color:#6b7280;font-size:13px;text-align:center}}.foot a{{color:#6b7280}}",
        crate::ui::ink_on(primary)
    );
    html! { (DOCTYPE) html {
        head { meta charset="utf-8"; meta name="viewport" content="width=device-width"; style { (PreEscaped(style)) } }
        body {
            div class="card" { p class="from" { (config.client.name) } (content) }
            div class="foot" { (footer) }
        }
    } }.into_string()
}

pub fn html(config: &Config, body: &str, name: &str, leave: &str) -> String {
    let safe_name = html! { (name) }.into_string();
    let content = PreEscaped(fill(&body_html(body), &safe_name));
    frame(config, content, html! {
        p { (config.client.name) @if !config.news.address.is_empty() { ", " (config.news.address) } }
        p { "You get this because you subscribed. " a href=(leave) { "Unsubscribe" } }
    })
}

pub fn text(config: &Config, body: &str, name: &str, leave: &str) -> String {
    format!("{}\n\n--\n{}, {}\nUnsubscribe: {leave}\n", fill(body, name), config.client.name, config.news.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_filled_in_with_a_fallback() {
        assert_eq!(fill("Hi {name|friend}, {name}! {names} {name", "Ann"), "Hi Ann, Ann! {names} {name");
        assert_eq!(fill("Hi {name|friend}!", ""), "Hi friend!");
    }

    #[test]
    fn only_harmless_html_comes_out() {
        let out = body_html("# Hello\n\nHi <script>x</script> [bad](javascript:alert(1)) [good](https://a.example)");
        assert!(out.contains("<h1>Hello</h1>") && out.contains("&lt;script&gt;") && out.contains("href=\"https://a.example\""), "{out}");
        assert!(!out.contains("javascript"), "{out}");
    }
}
