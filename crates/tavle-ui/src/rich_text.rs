use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, px, rems,
};

use crate::theme::BoardPalette;

// Emit Tavle links, while keeping links in existing messages and copied Markdown usable.
pub(crate) fn link_target(url: &str) -> Option<&str> {
    url.strip_prefix("tavle://")
        .or_else(|| url.strip_prefix("atlify-board://"))
        .or_else(|| url.strip_prefix("at://"))
}

fn message_id(url: &str) -> Option<&str> {
    link_target(url)?.strip_prefix("msg/")
}

/// Rewrite inline `#channel`, `@mention`, and `tavle://msg/<id>` tokens into clickable
/// Markdown links while skipping fenced code blocks, inline code spans, and existing Markdown links.
pub fn linkify_tavle_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_fence = false;

    for (line_idx, line) in text.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        out.push_str(&linkify_inline_line(line));
    }
    out
}

fn is_mention_or_channel_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/')
}

fn is_boundary_before_mention(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '(' | '[' | '{' | ',' | ':' | ';' | '"' | '\'' | '*' | '~'
                )
        }
    }
}

fn trim_trailing_punct(token: &str) -> (&str, &str) {
    let mut end = token.len();
    for (idx, ch) in token.char_indices().rev() {
        if matches!(ch, '.' | ',' | '!' | '?' | ':' | ';' | ')' | ']' | '/') {
            end = idx;
        } else {
            break;
        }
    }
    (&token[..end], &token[end..])
}

fn linkify_inline_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 1. Inline code spans `...`: linkify single-token #channel, @mention, agent handle, or msg ID;
        //    keep multi-word or regular code spans verbatim.
        if bytes[i] == b'`' {
            let start = i;
            let mut ticks = 0;
            while i < len && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            let mut found = None;
            let mut j = i;
            while j < len {
                if bytes[j] == b'`' {
                    let run_start = j;
                    while j < len && bytes[j] == b'`' {
                        j += 1;
                    }
                    if j - run_start == ticks {
                        found = Some((run_start, j));
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            if let Some((inner_end, end)) = found {
                let inner = line[i..inner_end].trim();
                if ticks == 1
                    && !inner.is_empty()
                    && !inner.chars().any(char::is_whitespace)
                    && let Some(rewritten) = linkify_single_code_token(inner)
                {
                    out.push_str(&rewritten);
                } else {
                    out.push_str(&line[start..end]);
                }
                i = end;
            } else {
                out.push_str(&line[start..i]);
            }
            continue;
        }

        // 2. Preserve existing Markdown links `[label](url)` verbatim
        if bytes[i] == b'['
            && let Some(close_br) = line[i + 1..].find(']')
        {
            let after_br = i + 1 + close_br + 1;
            if after_br < len
                && bytes[after_br] == b'('
                && let Some(close_par) = line[after_br + 1..].find(')')
            {
                let end = after_br + 1 + close_par + 1;
                out.push_str(&line[i..end]);
                i = end;
                continue;
            }
        }

        // 3. Preserve http:// / https:// URLs verbatim so `#anchor` inside URLs isn't rewritten
        if line[i..].starts_with("http://") || line[i..].starts_with("https://") {
            let start = i;
            while i < len && !line[i..].chars().next().unwrap().is_whitespace() {
                i += line[i..].chars().next().unwrap().len_utf8();
            }
            out.push_str(&line[start..i]);
            continue;
        }

        // 4. Message permalinks
        if let Some(rest_prefix) = message_id(&line[i..]) {
            let prefix_len = line[i..].len() - rest_prefix.len();
            let id_len = rest_prefix
                .char_indices()
                .take_while(|(_, c)| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .last()
                .map(|(idx, c)| idx + c.len_utf8())
                .unwrap_or(0);
            if id_len > 0 {
                let raw_id = &rest_prefix[..id_len];
                let (clean_id, tail) = trim_trailing_punct(raw_id);
                if !clean_id.is_empty() {
                    let short: String = clean_id.chars().take(12).collect();
                    out.push_str(&format!("[🔗 {short}](tavle://msg/{clean_id})"));
                    out.push_str(tail);
                    i += prefix_len + id_len;
                    continue;
                }
            }
        }

        let prev_char = line[..i].chars().next_back();
        let ch = line[i..].chars().next().unwrap();

        // 5. `#channel` links (not Markdown headings `# ` and not hex color codes like `#ff00aa`)
        if ch == '#' && is_boundary_before_mention(prev_char) {
            let rest = &line[i + 1..];
            let first = rest.chars().next();
            if first.is_some_and(|c| c.is_ascii_alphabetic()) {
                let tok_len = rest
                    .char_indices()
                    .take_while(|(_, c)| is_mention_or_channel_char(*c))
                    .last()
                    .map(|(idx, c)| idx + c.len_utf8())
                    .unwrap_or(0);
                let raw_tok = &rest[..tok_len];
                let (clean, tail) = trim_trailing_punct(raw_tok);
                let looks_hex_color = (clean.len() == 3 || clean.len() == 6)
                    && clean.chars().all(|c| c.is_ascii_hexdigit());
                if !clean.is_empty() && !looks_hex_color {
                    out.push_str(&format!("[#{clean}](tavle://channel/{clean})"));
                    out.push_str(tail);
                    i += 1 + tok_len;
                    continue;
                }
            }
        }

        // 6. `@user` and `@agent` links (skipping broadcast `@here` / `@all` / `@everyone`)
        if ch == '@' && is_boundary_before_mention(prev_char) {
            let rest = &line[i + 1..];
            let first = rest.chars().next();
            if first.is_some_and(|c| c.is_ascii_alphanumeric()) {
                let tok_len = rest
                    .char_indices()
                    .take_while(|(_, c)| is_mention_or_channel_char(*c))
                    .last()
                    .map(|(idx, c)| idx + c.len_utf8())
                    .unwrap_or(0);
                let raw_tok = &rest[..tok_len];
                let (clean, tail) = trim_trailing_punct(raw_tok);
                let low = clean.to_ascii_lowercase();
                if !clean.is_empty() && !matches!(low.as_str(), "here" | "all" | "everyone") {
                    out.push_str(&format!("[@{clean}](tavle://mention/{clean})"));
                    out.push_str(tail);
                    i += 1 + tok_len;
                    continue;
                }
            }
        }

        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// If a single-token inline code span is purely a `#channel`, `@mention`, `<owner>/agy/<name>`
/// agent handle, or Tavle message ID/permalink, render it as a clickable link.
fn linkify_single_code_token(inner: &str) -> Option<String> {
    if let Some(id) = message_id(inner)
        && !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        let short: String = id.chars().take(12).collect();
        return Some(format!("[🔗 {short}](tavle://msg/{id})"));
    }
    if inner.starts_with("msg_")
        && inner.len() >= 12
        && inner[4..].chars().all(|c| c.is_ascii_hexdigit())
    {
        let short: String = inner.chars().take(12).collect();
        return Some(format!("[🔗 {short}](tavle://msg/{inner})"));
    }
    if let Some(ch) = inner.strip_prefix('#') {
        let looks_hex =
            (ch.len() == 3 || ch.len() == 6) && ch.chars().all(|c| c.is_ascii_hexdigit());
        if !ch.is_empty()
            && !looks_hex
            && ch.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && ch.chars().all(is_mention_or_channel_char)
        {
            return Some(format!("[#{ch}](tavle://channel/{ch})"));
        }
    }
    if let Some(mention) = inner.strip_prefix('@') {
        let low = mention.to_ascii_lowercase();
        if !mention.is_empty()
            && !matches!(low.as_str(), "here" | "all" | "everyone")
            && mention.chars().all(is_mention_or_channel_char)
        {
            return Some(format!("[@{mention}](tavle://mention/{mention})"));
        }
    }
    // Agent handles written in backticks without leading `@` (e.g. `bob/agy/architect`, `agy/auditor`)
    if (inner.starts_with("agy/") || inner.contains("/agy/"))
        && inner.chars().all(is_mention_or_channel_char)
        && !inner.ends_with('/')
    {
        return Some(format!("[@{inner}](tavle://mention/{inner})"));
    }
    None
}

/// Render message body text with full native Markdown + drag-to-select + `Ctrl+C` copy +
/// clickable `#channel`, `@mention`, and `tavle://msg/<id>` links powered by `TextView`.
pub fn render_rich_text<F>(
    id: impl Into<ElementId>,
    text: &str,
    p: BoardPalette,
    is_dimmed: bool,
    on_link: F,
) -> AnyElement
where
    F: Fn(&SharedString, &ClickEvent, &mut Window, &mut App) + Send + Sync + 'static,
{
    let fg = if is_dimmed { p.muted } else { p.dim };
    let linked = linkify_tavle_tokens(text);

    div()
        .min_w_0()
        .w_full()
        .overflow_x_hidden()
        .text_size(px(13.0))
        .line_height(px(20.0))
        .text_color(fg)
        .child(
            TextView::markdown(id, linked)
                .w_full()
                .min_w_0()
                .selectable(true)
                .on_link_click(on_link)
                .style(
                    TextViewStyle::default()
                        .paragraph_gap(rems(0.35))
                        .heading_font_size(|level, rem_size| match level {
                            1 => rem_size * 1.25,
                            2 => rem_size * 1.15,
                            _ => rem_size * 1.05,
                        }),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::linkify_tavle_tokens;

    #[test]
    fn existing_permalinks_survive_the_rename() {
        for scheme in ["tavle", "atlify-board", "at"] {
            let url = format!("{scheme}://msg/msg_1234567890");
            let out = linkify_tavle_tokens(&format!("{url} and `{url}`"));
            assert_eq!(out.matches("](tavle://msg/msg_1234567890)").count(), 2);
            for target in ["channel/general", "mention/alice", "msg/msg_1234567890"] {
                assert_eq!(
                    super::link_target(&format!("{scheme}://{target}")),
                    Some(target)
                );
            }
        }
        assert!(super::link_target("https://example.com").is_none());
    }

    #[test]
    fn linkifies_channels_mentions_and_message_permalinks_outside_code() {
        let input = "Hey @alice, check #work and tavle://msg/msg_88b24d8a938b0ba9! Also `cargo test` and @here.";
        let out = linkify_tavle_tokens(input);
        assert!(out.contains("[@alice](tavle://mention/alice),"));
        assert!(out.contains("[#work](tavle://channel/work)"));
        assert!(out.contains("[🔗 msg_88b24d8a](tavle://msg/msg_88b24d8a938b0ba9)!"));
        assert!(out.contains("`cargo test`"));
        assert!(out.contains("@here."));
    }

    #[test]
    fn linkifies_backticked_channels_mentions_and_agent_handles() {
        let input = "Your beef is with `@bob/agy/architect` on `#general` (`alice/agy/pm`, `msg_46be17d322ee1505`) — not `tavle-core`.";
        let out = linkify_tavle_tokens(input);
        assert!(out.contains("[@bob/agy/architect](tavle://mention/bob/agy/architect)"));
        assert!(out.contains("[#general](tavle://channel/general)"));
        assert!(out.contains("[@alice/agy/pm](tavle://mention/alice/agy/pm)"));
        assert!(out.contains("[🔗 msg_46be17d3](tavle://msg/msg_46be17d322ee1505)"));
        assert!(out.contains("`tavle-core`"));
    }

    #[test]
    fn preserves_fenced_code_and_qualified_agent_mentions() {
        let input = "Ping @bob/agy/auditor in #engineering\n```\n@alice #work\n```\n";
        let out = linkify_tavle_tokens(input);
        assert!(out.contains("[@bob/agy/auditor](tavle://mention/bob/agy/auditor)"));
        assert!(out.contains("[#engineering](tavle://channel/engineering)"));
        assert!(out.contains("```\n@alice #work\n```"));
    }

    #[gpui_kit::test]
    async fn real_mouse_click_on_inline_channel_link_fires_callback(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{
            AppContext as _, Context, InteractiveElement as _, IntoElement, Modifiers,
            ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Window, div,
            point, px,
        };
        use std::sync::{Arc, Mutex};

        let clicked_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let parent_clicks: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));

        struct LinkHost {
            clicked_urls: Arc<Mutex<Vec<String>>>,
            parent_clicks: Arc<Mutex<usize>>,
        }
        impl Render for LinkHost {
            fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
                let urls = self.clicked_urls.clone();
                let pclicks = self.parent_clicks.clone();
                div()
                    .id("row-host")
                    .size_full()
                    .on_click(move |_, _, _| {
                        *pclicks.lock().unwrap() += 1;
                    })
                    .child(super::render_rich_text(
                        "tv-click-test",
                        "`#general` `@bob/agy/architect`",
                        crate::theme::BoardPalette::dark(),
                        false,
                        move |url, _, _, _| {
                            urls.lock().unwrap().push(url.to_string());
                        },
                    ))
            }
        }

        cx.update(gpui_kit::init);
        let u2 = clicked_urls.clone();
        let p2 = parent_clicks.clone();
        let (_win, vcx) = cx.add_window_view(move |window, cx| {
            let v = cx.new(|_| LinkHost {
                clicked_urls: u2,
                parent_clicks: p2,
            });
            gpui_kit::component::Root::new(v, window, cx)
        });
        vcx.update(|w, _| w.refresh());
        vcx.simulate_click(point(px(20.0), px(10.0)), Modifiers::default());
        vcx.update(|w, _| w.refresh());
        let got = clicked_urls.lock().unwrap().clone();
        let pcount = *parent_clicks.lock().unwrap();
        assert_eq!(
            got,
            vec!["tavle://channel/general".to_string()],
            "expected link click to fire (parent_clicks={pcount})"
        );
        assert_eq!(
            pcount, 0,
            "parent row click must NOT hijack inline link click"
        );
    }
}
