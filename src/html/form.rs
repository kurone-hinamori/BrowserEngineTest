//! Turning a `<form>` into the request it stands for.
//!
//! A form is the oldest way a page asks for something back, and it needs no
//! script: the markup names where to send the answer, how to send it, and
//! which controls make it up. Everything here is a read of the DOM — the
//! controls' current state already lives there as attributes (`value`,
//! `checked`, `selected`), written back when the user types or clicks, so what
//! is collected is what the page is showing.

use crate::html::{DomArena, DomHandle, DomNode, NodeId};

/// How a form's data reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMethod {
    /// The data goes in the URL's query, replacing whatever was there.
    Get,
    /// The data goes in the request body.
    Post,
}

/// A form, resolved into the one request that submitting it makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSubmission {
    /// The absolute URL to send to. For [`FormMethod::Get`] it already carries
    /// the encoded data as its query.
    pub url: String,
    pub method: FormMethod,
    /// The `application/x-www-form-urlencoded` body. Empty for a GET.
    pub body: String,
}

/// Read a node out of the arena.
fn node(arena: &DomArena, id: u32) -> Option<DomNode> {
    arena.get(DomHandle(NodeId::from_raw(id)))
}

/// The lowercased tag name of an element, or the empty string for anything else.
fn tag_of(node: &DomNode) -> String {
    node.tag_name()
        .map(|t| t.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Whether this node is a `<form>`.
fn is_form(arena: &DomArena, id: u32) -> bool {
    node(arena, id)
        .map(|n| tag_of(&n) == "form")
        .unwrap_or(false)
}

/// The form a control belongs to, if any.
///
/// Normally the nearest enclosing `<form>`, but a control may also name its
/// form by id — which is how a page puts a control somewhere the form element
/// cannot reach, such as inside a table it does not own.
pub fn form_owner(arena: &DomArena, node_id: u32) -> Option<u32> {
    let n = node(arena, node_id)?;
    if let Some(named) = n.get_attr("form").map(|v| v.trim().to_string())
        && !named.is_empty()
    {
        // A `form` attribute that names nothing leaves the control ownerless;
        // it does *not* fall back to the enclosing form.
        return arena.find_by_id(&named).filter(|&id| is_form(arena, id));
    }

    let mut current = n.parent;
    while let Some(nid) = current {
        let parent = arena.get(DomHandle(nid))?;
        if tag_of(&parent) == "form" {
            return Some(nid.index() as u32);
        }
        current = parent.parent;
    }
    None
}

/// The `<form>` that submitting from this node would submit.
///
/// The node may be the form itself, a control inside it, or anything nested in
/// one.
pub fn enclosing_form(arena: &DomArena, node_id: u32) -> Option<u32> {
    if is_form(arena, node_id) {
        return Some(node_id);
    }
    form_owner(arena, node_id)
}

/// Whether this control is switched off, and so contributes nothing.
///
/// A `<fieldset disabled>` disables everything inside it, which is how a page
/// greys out a whole section — a delivery address it is not ready to accept
/// yet, say.
fn is_disabled(arena: &DomArena, node_id: u32) -> bool {
    let Some(n) = node(arena, node_id) else {
        return false;
    };
    if n.get_attr("disabled").is_some() {
        return true;
    }
    let mut current = n.parent;
    while let Some(nid) = current {
        let Some(parent) = arena.get(DomHandle(nid)) else {
            return false;
        };
        if tag_of(&parent) == "fieldset" && parent.get_attr("disabled").is_some() {
            return true;
        }
        current = parent.parent;
    }
    false
}

/// The `<option>` elements of a `<select>`, in document order.
fn options_of(arena: &DomArena, select_id: u32, out: &mut Vec<u32>, depth: usize) {
    // select > optgroup > option is as deep as the nesting legitimately goes;
    // the guard is only so malformed markup cannot recurse forever.
    if depth > 4 {
        return;
    }
    let Some(n) = node(arena, select_id) else {
        return;
    };
    for child in n.children.iter().map(|c| c.index() as u32) {
        let Some(child_node) = node(arena, child) else {
            continue;
        };
        match tag_of(&child_node).as_str() {
            "option" => out.push(child),
            "optgroup" => options_of(arena, child, out, depth + 1),
            _ => {}
        }
    }
}

/// What an `<option>` submits: its `value`, or failing that its own text.
fn option_value(arena: &DomArena, option_id: u32) -> String {
    match node(arena, option_id).and_then(|n| n.get_attr("value").map(|v| v.to_string())) {
        Some(value) => value,
        None => arena.get_text_content(option_id).trim().to_string(),
    }
}

/// Normalise a value's line breaks to CRLF, as the form encoding requires.
fn normalize_newlines(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                out.push_str("\r\n");
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' => out.push_str("\r\n"),
            _ => out.push(c),
        }
    }
    out
}

/// Collect the name/value pairs a form submits.
///
/// `submitter` is the button that was pressed, if one was: a submit button
/// contributes its own name and value, and only the one actually pressed does.
/// Which button submitted is often the whole message — "save" and "delete" are
/// two buttons on one form.
pub fn form_data(arena: &DomArena, form_id: u32, submitter: Option<u32>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();

    // Walked in arena order, which is the order the parser built the tree in,
    // and so document order — which is the order a form's fields are expected
    // to arrive in.
    for id in 0..arena.len() as u32 {
        let Some(n) = node(arena, id) else { continue };
        let tag = tag_of(&n);
        if !matches!(tag.as_str(), "input" | "textarea" | "select" | "button") {
            continue;
        }
        if form_owner(arena, id) != Some(form_id) || is_disabled(arena, id) {
            continue;
        }

        let name = n.get_attr("name").unwrap_or_default().to_string();
        let value = n.get_attr("value").map(|v| v.to_string());
        let is_submitter = submitter == Some(id);

        match tag.as_str() {
            "input" => {
                let input_type = n
                    .get_attr("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "text".to_string());
                match input_type.as_str() {
                    "checkbox" | "radio" => {
                        // A box that is not ticked says nothing at all — it
                        // does not send an empty value.
                        if n.get_attr("checked").is_some() && !name.is_empty() {
                            pairs.push((name, value.unwrap_or_else(|| "on".to_string())));
                        }
                    }
                    "submit" => {
                        if is_submitter && !name.is_empty() {
                            pairs.push((name, value.unwrap_or_default()));
                        }
                    }
                    "image" => {
                        // An image button submits where it was clicked. That is
                        // not tracked yet, so it reports the origin, which is
                        // what submitting one from the keyboard sends too.
                        if is_submitter {
                            let prefix = if name.is_empty() {
                                String::new()
                            } else {
                                format!("{name}.")
                            };
                            pairs.push((format!("{prefix}x"), "0".to_string()));
                            pairs.push((format!("{prefix}y"), "0".to_string()));
                        }
                    }
                    // A reset or a plain button never contributes, pressed or not.
                    "reset" | "button" => {}
                    "file" => {
                        // Sending a file needs `multipart/form-data`, which we
                        // cannot encode yet. An empty field at least submits
                        // the form; the path would be a lie about what was sent.
                        if !name.is_empty() {
                            log::warn!(
                                "form field {name:?} is a file input; uploads are not supported yet, sending it empty"
                            );
                            pairs.push((name, String::new()));
                        }
                    }
                    _ => {
                        if !name.is_empty() {
                            pairs.push((name, value.unwrap_or_default()));
                        }
                    }
                }
            }
            "textarea" => {
                if !name.is_empty() {
                    // The typed value is written back as an attribute; an
                    // untouched textarea still holds its markup as its text.
                    let text = value.unwrap_or_else(|| arena.get_text_content(id));
                    pairs.push((name, normalize_newlines(&text)));
                }
            }
            "select" => {
                if name.is_empty() {
                    continue;
                }
                let mut options = Vec::new();
                options_of(arena, id, &mut options, 0);
                let chosen: Vec<u32> = options
                    .iter()
                    .copied()
                    .filter(|&opt| {
                        node(arena, opt)
                            .map(|o| o.get_attr("selected").is_some())
                            .unwrap_or(false)
                            && !is_disabled(arena, opt)
                    })
                    .collect();

                if chosen.is_empty() && n.get_attr("multiple").is_none() {
                    // A dropdown always has something chosen: with no
                    // `selected` in the markup it is showing its first option,
                    // and that is what it submits.
                    if let Some(&first) = options.iter().find(|&&opt| !is_disabled(arena, opt)) {
                        pairs.push((name.clone(), option_value(arena, first)));
                    }
                } else {
                    for opt in chosen {
                        pairs.push((name.clone(), option_value(arena, opt)));
                    }
                }
            }
            "button" => {
                let button_type = n
                    .get_attr("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "submit".to_string());
                if button_type == "submit" && is_submitter && !name.is_empty() {
                    pairs.push((name, value.unwrap_or_default()));
                }
            }
            _ => {}
        }
    }

    pairs
}

/// Whether this element, if clicked, submits its form.
pub fn is_submit_control(arena: &DomArena, node_id: u32) -> bool {
    let Some(n) = node(arena, node_id) else {
        return false;
    };
    match tag_of(&n).as_str() {
        "input" => matches!(
            n.get_attr("type")
                .map(|t| t.trim().to_ascii_lowercase())
                .unwrap_or_default()
                .as_str(),
            "submit" | "image"
        ),
        // A `<button>` with no type is a submit button; that is the default the
        // spec gives it, and pages lean on it constantly.
        "button" => {
            n.get_attr("type")
                .map(|t| t.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "submit".to_string())
                == "submit"
        }
        _ => false,
    }
}

/// Percent-encode one name or value for `application/x-www-form-urlencoded`.
///
/// Not the same as encoding a URL path: a space becomes `+` here, and only the
/// unreserved set survives untouched.
fn encode_component(value: &str, out: &mut String) {
    for byte in value.as_bytes() {
        match byte {
            b' ' => out.push('+'),
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
}

/// Encode a form data set as `application/x-www-form-urlencoded`.
pub fn encode_form_data(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (name, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        encode_component(name, &mut out);
        out.push('=');
        encode_component(value, &mut out);
    }
    out
}

/// Replace a URL's query, dropping any fragment.
///
/// Replacing rather than appending is what a GET form does: the action's own
/// query is discarded, because the form's fields are the whole question. A
/// search form pointed at `/s?k=old` submits `/s?k=new`, not both.
fn with_query(url: &str, query: &str) -> String {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let path = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// Resolve a form and the button that submitted it into one request.
///
/// `base_url` resolves a relative `action`; `document_url` is what an absent or
/// empty `action` means — a form with no action submits to the page it is on.
pub fn build_submission(
    arena: &DomArena,
    form_id: u32,
    submitter: Option<u32>,
    base_url: &str,
    document_url: &str,
) -> Option<FormSubmission> {
    let form = node(arena, form_id)?;
    let submitter_node = submitter.and_then(|id| node(arena, id));

    // A submit button may override where and how the form goes — a "save
    // draft" button next to "publish" is usually exactly this.
    let attr_of = |name: &str, overridden_by: &str| -> Option<String> {
        submitter_node
            .as_ref()
            .and_then(|n| n.get_attr(overridden_by).map(|v| v.trim().to_string()))
            .filter(|v| !v.is_empty())
            .or_else(|| form.get_attr(name).map(|v| v.trim().to_string()))
    };

    let action = attr_of("action", "formaction").unwrap_or_default();
    let url = if action.is_empty() {
        document_url.to_string()
    } else if base_url.is_empty() {
        action
    } else {
        crate::network::resolve_url(base_url, &action)
    };

    let method = match attr_of("method", "formmethod")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "post" => FormMethod::Post,
        _ => FormMethod::Get,
    };

    let enctype = attr_of("enctype", "formenctype").unwrap_or_default();
    if method == FormMethod::Post && enctype.to_ascii_lowercase().contains("multipart") {
        log::warn!(
            "form declares enctype {enctype:?}; sending it as application/x-www-form-urlencoded instead"
        );
    }

    let encoded = encode_form_data(&form_data(arena, form_id, submitter));

    Some(match method {
        FormMethod::Get => FormSubmission {
            url: with_query(&url, &encoded),
            method,
            body: String::new(),
        },
        FormMethod::Post => FormSubmission {
            url: url.split('#').next().unwrap_or(&url).to_string(),
            method,
            body: encoded,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(html: &str) -> DomArena {
        crate::html::parse_html(html)
    }

    /// The id of the first element with this tag.
    fn first(arena: &DomArena, tag: &str) -> u32 {
        arena.find_by_tag(tag).expect("element not found")
    }

    /// The id of the element carrying this `name`.
    fn by_name(arena: &DomArena, name: &str) -> u32 {
        (0..arena.len() as u32)
            .find(|&id| {
                node(arena, id)
                    .and_then(|n| n.get_attr("name").map(|v| v.to_string()))
                    .as_deref()
                    == Some(name)
            })
            .expect("named element not found")
    }

    #[test]
    fn collects_text_and_hidden_fields_in_document_order() {
        let arena = parse(
            r#"<form action="/s">
                 <input type="hidden" name="ref" value="nb_sb">
                 <input type="text" name="k" value="rust">
               </form>"#,
        );
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![
                ("ref".to_string(), "nb_sb".to_string()),
                ("k".to_string(), "rust".to_string()),
            ]
        );
    }

    #[test]
    fn skips_unchecked_boxes_and_disabled_fields() {
        let arena = parse(
            r#"<form>
                 <input type="checkbox" name="on" value="1" checked>
                 <input type="checkbox" name="off" value="1">
                 <input type="text" name="dead" value="x" disabled>
                 <fieldset disabled><input type="text" name="grouped" value="y"></fieldset>
               </form>"#,
        );
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("on".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn a_ticked_box_without_a_value_says_on() {
        let arena = parse(r#"<form><input type="checkbox" name="agree" checked></form>"#);
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("agree".to_string(), "on".to_string())]
        );
    }

    #[test]
    fn only_the_pressed_button_contributes() {
        let arena = parse(
            r#"<form>
                 <input type="text" name="q" value="x">
                 <button type="submit" name="act" value="save">Save</button>
                 <button type="submit" name="act" value="delete">Delete</button>
               </form>"#,
        );
        let form = first(&arena, "form");
        let buttons: Vec<u32> = (0..arena.len() as u32)
            .filter(|&id| {
                node(&arena, id)
                    .map(|n| tag_of(&n) == "button")
                    .unwrap_or(false)
            })
            .collect();

        assert_eq!(
            form_data(&arena, form, Some(buttons[1])),
            vec![
                ("q".to_string(), "x".to_string()),
                ("act".to_string(), "delete".to_string()),
            ]
        );
        // With nothing pressed — a form submitted by pressing Enter in a text
        // field — no button is named.
        assert_eq!(
            form_data(&arena, form, None),
            vec![("q".to_string(), "x".to_string())]
        );
    }

    #[test]
    fn a_dropdown_submits_its_first_option_when_none_is_marked() {
        let arena = parse(
            r#"<form>
                 <select name="cat">
                   <option value="all">All</option>
                   <option value="books">Books</option>
                 </select>
               </form>"#,
        );
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("cat".to_string(), "all".to_string())]
        );
    }

    #[test]
    fn a_selected_option_wins_and_falls_back_to_its_text() {
        let arena = parse(
            r#"<form>
                 <select name="cat">
                   <option value="all">All</option>
                   <option selected>Books</option>
                 </select>
               </form>"#,
        );
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("cat".to_string(), "Books".to_string())]
        );
    }

    #[test]
    fn a_control_can_name_its_form_from_outside_it() {
        let arena = parse(
            r#"<form id="login"><input type="text" name="user" value="a"></form>
               <input type="password" name="pass" value="b" form="login">
               <input type="text" name="stray" value="c">"#,
        );
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![
                ("user".to_string(), "a".to_string()),
                ("pass".to_string(), "b".to_string()),
            ]
        );
    }

    #[test]
    fn a_textarea_submits_its_markup_until_it_is_typed_into() {
        let arena = parse("<form><textarea name=\"note\">hello\nthere</textarea></form>");
        let form = first(&arena, "form");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("note".to_string(), "hello\r\nthere".to_string())]
        );

        let typed = by_name(&arena, "note");
        arena.set_attribute(typed, "value", "typed");
        assert_eq!(
            form_data(&arena, form, None),
            vec![("note".to_string(), "typed".to_string())]
        );
    }

    #[test]
    fn encoding_uses_plus_for_space_and_percent_for_the_rest() {
        let pairs = vec![
            ("k".to_string(), "rust programming".to_string()),
            ("token".to_string(), "a/b+c=d".to_string()),
            ("q".to_string(), "日本".to_string()),
        ];
        assert_eq!(
            encode_form_data(&pairs),
            "k=rust+programming&token=a%2Fb%2Bc%3Dd&q=%E6%97%A5%E6%9C%AC"
        );
    }

    #[test]
    fn a_get_form_replaces_the_actions_query() {
        let arena = parse(
            r#"<form action="/s?k=old&stale=1" method="get">
                 <input type="text" name="k" value="new">
               </form>"#,
        );
        let form = first(&arena, "form");
        let submission = build_submission(
            &arena,
            form,
            None,
            "https://www.amazon.co.jp/",
            "https://www.amazon.co.jp/",
        )
        .unwrap();
        assert_eq!(submission.method, FormMethod::Get);
        assert_eq!(submission.url, "https://www.amazon.co.jp/s?k=new");
        assert!(submission.body.is_empty());
    }

    #[test]
    fn a_post_form_keeps_its_action_and_carries_a_body() {
        let arena = parse(
            r#"<form method="POST" action="/ax/claim?policy=Retail">
                 <input type="hidden" name="anti-csrftoken-a2z" value="tok/en">
                 <input type="email" name="email" value="a@example.com">
                 <input type="submit" value="Continue">
               </form>"#,
        );
        let form = first(&arena, "form");
        let submission = build_submission(
            &arena,
            form,
            None,
            "https://www.amazon.co.jp/gp/sign-in.html",
            "https://www.amazon.co.jp/gp/sign-in.html",
        )
        .unwrap();
        assert_eq!(submission.method, FormMethod::Post);
        assert_eq!(
            submission.url,
            "https://www.amazon.co.jp/ax/claim?policy=Retail"
        );
        assert_eq!(
            submission.body,
            "anti-csrftoken-a2z=tok%2Fen&email=a%40example.com"
        );
    }

    #[test]
    fn a_form_with_no_action_submits_to_the_page_it_is_on() {
        let arena = parse(r#"<form method="post"><input name="a" value="1"></form>"#);
        let form = first(&arena, "form");
        let page = "https://example.com/cart/view.html?x=1#frag";
        let submission = build_submission(&arena, form, None, page, page).unwrap();
        assert_eq!(submission.url, "https://example.com/cart/view.html?x=1");
    }

    #[test]
    fn a_button_can_override_where_the_form_goes() {
        let arena = parse(
            r#"<form action="/a" method="get">
                 <input name="q" value="1">
                 <button type="submit" formaction="/b" formmethod="post">Go</button>
               </form>"#,
        );
        let form = first(&arena, "form");
        let button = first(&arena, "button");
        let submission = build_submission(
            &arena,
            form,
            Some(button),
            "https://example.com/",
            "https://example.com/",
        )
        .unwrap();
        assert_eq!(submission.method, FormMethod::Post);
        assert_eq!(submission.url, "https://example.com/b");
        assert_eq!(submission.body, "q=1");
    }

    #[test]
    fn the_enclosing_form_is_found_from_any_control_within_it() {
        let arena = parse(r#"<form><div><span><input name="q"></span></div></form>"#);
        let form = first(&arena, "form");
        let input = first(&arena, "input");
        assert_eq!(enclosing_form(&arena, input), Some(form));
        assert_eq!(enclosing_form(&arena, form), Some(form));
    }

    #[test]
    fn a_bare_input_belongs_to_no_form() {
        let arena = parse(r#"<div><input name="q"></div>"#);
        let input = first(&arena, "input");
        assert_eq!(enclosing_form(&arena, input), None);
    }

    #[test]
    fn submit_controls_are_recognised_and_plain_buttons_are_not() {
        let arena = parse(
            r#"<form>
                 <input type="submit" name="go">
                 <input type="text" name="q">
                 <button name="b1">Default</button>
                 <button type="button" name="b2">Inert</button>
               </form>"#,
        );
        assert!(is_submit_control(&arena, by_name(&arena, "go")));
        assert!(!is_submit_control(&arena, by_name(&arena, "q")));
        assert!(is_submit_control(&arena, by_name(&arena, "b1")));
        assert!(!is_submit_control(&arena, by_name(&arena, "b2")));
    }
}
