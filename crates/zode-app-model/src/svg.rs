//! Minimal, conservative SVG probe for inline vector previews.
//!
//! Only the simplest documents are accepted: a single `<svg>` root with a
//! square origin-at-zero `viewBox` containing exactly one `<path>`, whose
//! `d` and optional hex `fill` are extracted. Everything else - extra
//! elements, scripts, images, `<use>`, `xlink:href`, external references,
//! SMIL animation, styles, transforms, malformed `d` data - is rejected so
//! the caller falls back to the existing placeholder path. The scanner is
//! deliberately stricter than the SVG spec and never evaluates, executes,
//! or resolves anything: the output is pure display data (rich-content-v1
//! section 6 - SVG is external data, display-only, no embedded script, no
//! network or file resolution).
//!
//! Prefer false negatives over false positives: a document this module
//! rejects is merely shown as a placeholder; one it accepts is drawn from
//! attacker-visible file content.

/// One inlineable vector graphic extracted from a simple SVG document.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorPath {
    /// The `<path>`'s `d` attribute, verbatim.
    pub d: String,
    /// Side length of the square `viewBox` (`0 0 N N`, `N > 0`).
    pub view_box: f32,
    /// The `fill` attribute as RGBA bytes when it is a plain hex color
    /// (`#rgb`/`#rgba`/`#rrggbb`/`#rrggbbaa`). `None` when the path
    /// carries no `fill`; the UI then paints its design-token foreground,
    /// which stays legible in both light and dark themes.
    pub fill: Option<[u8; 4]>,
}

/// Parses `source` and returns the single-path vector it describes, or
/// `None` when the document is not one of the accepted simple shapes.
pub fn extract_simple_vector_path(source: &str) -> Option<VectorPath> {
    let mut cursor = Cursor::new(source);
    cursor.skip_trivia();
    // Classic XML declaration is fine (it never executes anything).
    if cursor.consume_literal("<?xml") {
        cursor.skip_until_angle_close()?;
        cursor.skip_trivia();
    }
    // Anything else starting with `<` + `!` is a doctype/CDATA - reject
    // (a SYSTEM doctype is an external reference).
    if cursor.starts_with("<!") {
        return None;
    }
    let root = cursor.open_element()?;
    if root.name != "svg" {
        return None;
    }
    let view_box = square_viewbox(
        root.attrs
            .iter()
            .find(|(name, _)| name == "viewBox")
            .map(|(_, v)| v),
    )?;
    for (name, _) in &root.attrs {
        if !matches!(
            name.as_str(),
            "xmlns" | "xmlns:xlink" | "viewBox" | "width" | "height"
        ) {
            return None;
        }
    }

    // Exactly one <path> element inside the root; nothing else.
    cursor.skip_trivia();
    let path = cursor.open_element()?;
    if path.name != "path" {
        return None;
    }
    let mut d: Option<String> = None;
    let mut fill: Option<[u8; 4]> = None;
    for (name, value) in &path.attrs {
        match name.as_str() {
            "d" => d = Some(value.clone()),
            "fill" => fill = Some(parse_hex_color(value)?),
            // stroke / stroke-width / transform / fill-rule / opacity /
            // style / class / href... - none of these are rendered, so a
            // document that uses them is not a simple path.
            _ => return None,
        }
    }
    let d = d?;
    if !valid_path_d(&d) {
        return None;
    }
    if !path.self_closing {
        cursor.skip_trivia();
        if !cursor.consume_literal("</path") {
            return None;
        }
        cursor.closing_tag_end()?;
    }

    // The document must end with </svg> and nothing else.
    cursor.skip_trivia();
    if !cursor.consume_literal("</svg") {
        return None;
    }
    cursor.closing_tag_end()?;
    cursor.skip_trivia();
    if !cursor.is_empty() {
        return None;
    }
    Some(VectorPath { d, view_box, fill })
}

/// Parses `0 0 N N` (whitespace- or comma-separated) with `N > 0` and
/// finite. Any other viewBox (non-zero min-x/min-y, non-square, malformed)
/// is rejected - `svg_path_with_viewbox` renders a scalar origin-at-zero
/// square.
fn square_viewbox(value: Option<&String>) -> Option<f32> {
    let value = value?.trim();
    let parts = value
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() != 4 {
        return None;
    }
    let min_x: f32 = parts[0].parse().ok()?;
    let min_y: f32 = parts[1].parse().ok()?;
    let width: f32 = parts[2].parse().ok()?;
    let height: f32 = parts[3].parse().ok()?;
    if min_x != 0.0 || min_y != 0.0 || width <= 0.0 || height <= 0.0 {
        return None;
    }
    if !width.is_finite() || width != height {
        return None;
    }
    Some(width)
}

/// Parses `#rgb`, `#rgba`, `#rrggbb` and `#rrggbbaa` into RGBA bytes.
/// Every other value (named colors, `rgb()`, `url(...)`, `none`,
/// `currentColor`) is rejected - never guessed or inherited.
fn parse_hex_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.trim().strip_prefix('#')?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |s: &str| u8::from_str_radix(s, 16).ok();
    // One hex digit as its numeric value.
    let nibble = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    };
    let duplicated = |byte: u8| {
        let value = nibble(byte)?;
        Some(value * 16 + value)
    };
    match hex.len() {
        3 => {
            let bytes = hex.as_bytes();
            Some([
                duplicated(bytes[0])?,
                duplicated(bytes[1])?,
                duplicated(bytes[2])?,
                255,
            ])
        }
        4 => {
            let bytes = hex.as_bytes();
            Some([
                duplicated(bytes[0])?,
                duplicated(bytes[1])?,
                duplicated(bytes[2])?,
                duplicated(bytes[3])?,
            ])
        }
        6 => Some([
            channel(&hex[0..2])?,
            channel(&hex[2..4])?,
            channel(&hex[4..6])?,
            255,
        ]),
        8 => Some([
            channel(&hex[0..2])?,
            channel(&hex[2..4])?,
            channel(&hex[4..6])?,
            channel(&hex[6..8])?,
        ]),
        _ => None,
    }
}

/// Validates the SVG path `d` grammar: known command letters, the first
/// command is a moveto, correct argument counts (including implicit
/// repeats), well-formed numbers, and no trailing garbage. The render
/// backend's skia parser is the drawing authority; this check exists so a
/// `VectorPath` that passes here never renders as an empty card.
fn valid_path_d(d: &str) -> bool {
    // The grammar is pure ASCII; anything else is rejected outright.
    if !d.is_ascii() {
        return false;
    }
    let bytes = d.trim().as_bytes();
    if !matches!(bytes.first(), Some(b'M') | Some(b'm')) {
        return false;
    }
    // (command letter, remaining args, implicitly repeatable).
    let mut command: Option<(u8, usize, bool)> = None;
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let byte = bytes[index];
        if byte == b',' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            // comma-wsp allows at most one comma between tokens, and a
            // comma may only separate arguments - never precede a command
            // letter or another comma.
            if matches!(
                bytes.get(index),
                Some(byte) if *byte == b',' || byte.is_ascii_alphabetic()
            ) {
                return false;
            }
            continue;
        }
        if byte.is_ascii_alphabetic() {
            index += 1;
            command = match byte {
                b'Z' | b'z' => None,
                b'M' | b'm' | b'L' | b'l' | b'T' | b't' => Some((byte, 2, true)),
                b'H' | b'h' | b'V' | b'v' => Some((byte, 1, true)),
                b'C' | b'c' => Some((byte, 6, true)),
                b'S' | b's' | b'Q' | b'q' => Some((byte, 4, true)),
                // Elliptical arcs do not repeat implicitly.
                b'A' | b'a' => Some((byte, 7, false)),
                _ => return false,
            };
            continue;
        }
        // A number must belong to a pending (or implicitly repeating)
        // command.
        let Some((letter, remaining, repeatable)) = command else {
            return false;
        };
        if remaining == 0 {
            if !repeatable {
                return false;
            }
            command = Some((letter, full_arity(letter), true));
        }
        let Some(len) = svg_number_len(&bytes[index..]) else {
            return false;
        };
        index += len;
        command.as_mut().expect("revalidated above").1 -= 1;
    }
    // Every command must be satisfied (or be a closepath) at EOF.
    matches!(command, None | Some((_, 0, _)))
}

fn full_arity(letter: u8) -> usize {
    match letter {
        b'M' | b'm' | b'L' | b'l' | b'T' | b't' => 2,
        b'H' | b'h' | b'V' | b'v' => 1,
        b'C' | b'c' => 6,
        b'S' | b's' | b'Q' | b'q' => 4,
        _ => unreachable!("only repeatable commands reach full_arity"),
    }
}

/// Length (in bytes) of the SVG number starting at `bytes`, or `None`
/// when `bytes` does not begin a number.
fn svg_number_len(bytes: &[u8]) -> Option<usize> {
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        index += 1;
    }
    let int_start = index;
    while matches!(bytes.get(index), Some(b) if b.is_ascii_digit()) {
        index += 1;
    }
    let has_int = index > int_start;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let frac_start = index;
        while matches!(bytes.get(index), Some(b) if b.is_ascii_digit()) {
            index += 1;
        }
        // Neither an integer part nor a fraction: bare "." or "+"/"-".
        if !has_int && index == frac_start {
            return None;
        }
    }
    if !has_int && index == int_start {
        return None;
    }
    if matches!(bytes.get(index), Some(b'E') | Some(b'e')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+') | Some(b'-')) {
            index += 1;
        }
        let exp_start = index;
        while matches!(bytes.get(index), Some(b) if b.is_ascii_digit()) {
            index += 1;
        }
        // "1e" / "1e+" without exponent digits is malformed.
        if index == exp_start {
            return None;
        }
    }
    Some(index)
}

/// Byte-level cursor over the source. All advances land on ASCII
/// delimiters, so slicing at byte offsets never splits a UTF-8 character.
struct Cursor<'a> {
    rest: &'a str,
}

impl<'a> Cursor<'a> {
    fn new(source: &'a str) -> Self {
        Self { rest: source }
    }

    fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    fn starts_with(&self, literal: &str) -> bool {
        self.rest.starts_with(literal)
    }

    fn consume_literal(&mut self, literal: &str) -> bool {
        if self.rest.starts_with(literal) {
            self.rest = &self.rest[literal.len()..];
            true
        } else {
            false
        }
    }

    /// Skips whitespace and `<!-- ... -->` comments (a comment that is
    /// never closed consumes the remainder, which then fails downstream).
    fn skip_trivia(&mut self) {
        loop {
            let before = self.rest.len();
            while self
                .rest
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_whitespace)
            {
                self.rest = &self.rest[1..];
            }
            if self.consume_literal("<!--") {
                match self.rest.find("-->") {
                    Some(end) => self.rest = &self.rest[end + 3..],
                    None => self.rest = "",
                }
            }
            if self.rest.len() == before {
                break;
            }
        }
    }

    /// Consumes up to and including the next `>` (used for the XML
    /// declaration). `None` when no `>` exists.
    fn skip_until_angle_close(&mut self) -> Option<()> {
        let end = self.rest.find('>')?;
        self.rest = &self.rest[end + 1..];
        Some(())
    }

    /// Consumes a closing tag's remainder: optional whitespace, then
    /// `>`. Rejects `</pathx>`-style mismatches - nothing but the tag
    /// name just consumed may precede the angle bracket.
    fn closing_tag_end(&mut self) -> Option<()> {
        let end = self.rest.find('>')?;
        let between = &self.rest[..end];
        if !between.is_empty() && !between.bytes().all(|b| b.is_ascii_whitespace()) {
            return None;
        }
        self.rest = &self.rest[end + 1..];
        Some(())
    }

    /// Parses `<name attr="value" ...>` or `<name .../>`. `None` on
    /// any malformed markup.
    fn open_element(&mut self) -> Option<Element> {
        if !self.consume_literal("<") {
            return None;
        }
        let name = self.consume_name();
        if name.is_empty() {
            return None;
        }
        let mut attrs = Vec::new();
        loop {
            self.skip_ascii_whitespace();
            if self.consume_literal("/>") {
                return Some(Element {
                    name,
                    attrs,
                    self_closing: true,
                });
            }
            if self.consume_literal(">") {
                return Some(Element {
                    name,
                    attrs,
                    self_closing: false,
                });
            }
            let attr_name = self.consume_name();
            if attr_name.is_empty() {
                return None;
            }
            self.skip_ascii_whitespace();
            if !self.consume_literal("=") {
                return None;
            }
            self.skip_ascii_whitespace();
            let quote = self.rest.as_bytes().first().copied()?;
            if quote != b'"' && quote != b'\'' {
                return None;
            }
            self.rest = &self.rest[1..];
            let end = self.rest.find(quote as char)?;
            let value = &self.rest[..end];
            self.rest = &self.rest[end + 1..];
            attrs.push((attr_name, value.to_owned()));
        }
    }

    fn skip_ascii_whitespace(&mut self) {
        while self
            .rest
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.rest = &self.rest[1..];
        }
    }

    /// Longest run of XML-name characters (ASCII letters, digits, `-`,
    /// `_`, `.`, `:`); empty when the cursor is not on a name.
    fn consume_name(&mut self) -> String {
        let bytes = self.rest.as_bytes();
        let mut len = 0;
        while bytes
            .get(len)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            len += 1;
        }
        let name = self.rest[..len].to_owned();
        self.rest = &self.rest[len..];
        name
    }
}

struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    self_closing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;

    #[test]
    fn simple_path_extracts_d_and_viewbox() {
        let vector = extract_simple_vector_path(SIMPLE).expect("simple path should extract");
        assert_eq!(vector.d, "M4 4h16v16H4z");
        assert_eq!(vector.view_box, 24.0);
        assert_eq!(vector.fill, None);
    }

    #[test]
    fn path_with_hex_fill_extracts_rgba_bytes() {
        let source = r##"<svg viewBox="0 0 16 16"><path d="M0 0L16 16" fill="#ff8800"/></svg>"##;
        let vector = extract_simple_vector_path(source).expect("hex fill should extract");
        assert_eq!(vector.fill, Some([0xff, 0x88, 0x00, 0xff]));
    }

    #[test]
    fn shorthand_and_alpha_hex_fills_are_accepted() {
        let source = r##"<svg viewBox="0 0 1 1"><path d="M0 0h1v1z" fill="#abc"/></svg>"##;
        assert_eq!(
            extract_simple_vector_path(source).unwrap().fill,
            Some([0xaa, 0xbb, 0xcc, 0xff])
        );
        let source = r##"<svg viewBox="0 0 1 1"><path d="M0 0h1v1z" fill="#1a2b3c4d"/></svg>"##;
        assert_eq!(
            extract_simple_vector_path(source).unwrap().fill,
            Some([0x1a, 0x2b, 0x3c, 0x4d])
        );
    }

    #[test]
    fn non_hex_or_unsupported_fills_fall_back() {
        for fill in [
            "none",
            "currentColor",
            "red",
            "rgb(1,2,3)",
            "url(#grad)",
            "#12",
        ] {
            let source =
                format!(r#"<svg viewBox="0 0 1 1"><path d="M0 0h1v1z" fill="{fill}"/></svg>"#);
            assert!(
                extract_simple_vector_path(&source).is_none(),
                "fill {fill:?} must be rejected"
            );
        }
    }

    #[test]
    fn whitespace_comments_and_prolog_are_tolerated() {
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- icon -->
<svg viewBox="0 0 24 24">
  <!-- body -->
  <path d="M0 0 L24 24"/>
</svg>
"#;
        let vector = extract_simple_vector_path(source).expect("prolog/comments ok");
        assert_eq!(vector.view_box, 24.0);
    }

    #[test]
    fn multi_element_documents_fall_back() {
        let source = r#"<svg viewBox="0 0 24 24"><rect x="0" y="0" width="24" height="24"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24"><g><path d="M0 0h24v24z"/></g></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source =
            r#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24z"/><path d="M1 1h2v2z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn scripts_and_active_elements_fall_back() {
        let source =
            r#"<svg viewBox="0 0 24 24"><script>alert(1)</script><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24" onload="alert(1)"><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        for element in [
            "image",
            "use",
            "animate",
            "animateTransform",
            "set",
            "a",
            "style",
        ] {
            let source = format!(
                r#"<svg viewBox="0 0 24 24"><{element} href="x"/><path d="M0 0h24v24z"/></svg>"#
            );
            assert!(
                extract_simple_vector_path(&source).is_none(),
                "{element} must fall back"
            );
        }
    }

    #[test]
    fn external_references_fall_back() {
        let source = r#"<!DOCTYPE svg SYSTEM "https://evil.example/x.dtd"><svg viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24z" fill="url(https://evil.example/g)"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r##"<svg xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 24 24"><path xlink:href="#x" d="M0 0h24v24z"/></svg>"##;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn malformed_d_data_falls_back() {
        let bad = [
            "",                           // empty
            "L 10 10",                    // not starting with moveto
            "M 10 10 L",                  // dangling command
            "M 10",                       // missing y
            "M 10 10 L 5",                // one arg instead of two
            "M 10 10 A 5 5 0 0 1",        // arc missing args
            "M 10 10 Z 5",                // number after closepath
            "M 10 10 C 1 2",              // curve missing args
            "M 10, 10, L 1 1",            // comma before command letter
            "M 1e 1",                     // bad exponent
            "M 10 10 Q 1 2 3",            // quad missing arg
            "M0 0h1v1z garbage",          // trailing text
            "M0 0h1v1z M",                // trailing bare moveto
            "M0 0 A 5 5 0 0 1 10 0 20 0", // arc cannot repeat implicitly
        ];
        for d in bad {
            let source = format!(r#"<svg viewBox="0 0 24 24"><path d="{d}"/></svg>"#);
            assert!(
                extract_simple_vector_path(&source).is_none(),
                "d {d:?} must fall back"
            );
        }
    }

    #[test]
    fn valid_complex_d_is_accepted() {
        // Arcs, implicit repeats, exponents, negative numbers, closepath.
        let d = "M10 10 a 5 5 0 0 1 10 0 A 5 5 0 0 1 30 10 h-20 z M40 40l1e1 0 -2 2 q1 1 2 0 t2 2 s1 1 2 0 c1 1 2 2 3 0 z";
        let source = format!(r#"<svg viewBox="0 0 64 64"><path d="{d}"/></svg>"#);
        assert!(extract_simple_vector_path(&source).is_some());
    }

    #[test]
    fn path_attributes_beyond_d_and_fill_fall_back() {
        for attr in [
            "stroke=\"#000\"",
            "stroke-width=\"2\"",
            "transform=\"rotate(45)\"",
            "fill-rule=\"evenodd\"",
            "opacity=\"0.5\"",
            "style=\"fill:red\"",
            "class=\"icon\"",
            "id=\"x\"",
        ] {
            let source =
                format!(r#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24z" {attr}/></svg>"#);
            assert!(
                extract_simple_vector_path(&source).is_none(),
                "attr {attr} must fall back"
            );
        }
    }

    #[test]
    fn viewbox_must_be_square_origin_at_zero() {
        let cases = [
            r#"<svg><path d="M0 0h1v1z"/></svg>"#, // no viewBox
            r#"<svg viewBox="1 0 24 24"><path d="M0 0h1v1z"/></svg>"#, // min-x != 0
            r#"<svg viewBox="0 1 24 24"><path d="M0 0h1v1z"/></svg>"#, // min-y != 0
            r#"<svg viewBox="0 0 24 48"><path d="M0 0h1v1z"/></svg>"#, // non-square
            r#"<svg viewBox="0 0 0 0"><path d="M0 0h1v1z"/></svg>"#, // zero size
            r#"<svg viewBox="0 0 -24 24"><path d="M0 0h1v1z"/></svg>"#, // negative
            r#"<svg viewBox="0 0 NaN 24"><path d="M0 0h1v1z"/></svg>"#, // NaN
            r#"<svg viewBox="0 0 24"><path d="M0 0h1v1z"/></svg>",     // three numbers
            r#"<svg viewBox="0 0 inf inf"><path d="M0 0h1v1z"/></svg>"#,
        ];
        for source in cases {
            assert!(extract_simple_vector_path(source).is_none(), "{source}");
        }
    }

    #[test]
    fn root_and_path_attributes_are_whitelisted() {
        let source =
            r#"<svg width="48" height="48" viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_some());
        let source =
            r#"<svg style="display:none" viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg class="i" viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn stray_text_or_trailing_content_falls_back() {
        let source = r#"<svg viewBox="0 0 24 24">hello<path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24z"/>junk</svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg><svg viewBox="0 0 1 1"><path d="M0 0h1v1z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn self_closed_svg_without_path_falls_back() {
        let source = r#"<svg viewBox="0 0 24 24"/>"#;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn uppercase_or_prefixed_elements_fall_back() {
        let source = r#"<SVG viewBox="0 0 24 24"><path d="M0 0h24v24z"/></SVG>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg:svg viewBox="0 0 24 24"><path d="M0 0h24v24z"/></svg:svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
        let source = r#"<svg viewBox="0 0 24 24"><svg:path d="M0 0h24v24z"/></svg>"#;
        assert!(extract_simple_vector_path(source).is_none());
    }

    #[test]
    fn numbers_with_exponents_and_signs_validate() {
        for d in [
            "M+1.5e2 -2E-1",
            "M.5 .5",
            "M10.5 10.5",
            "M1 1v1e1",
            "M1,2 3,4",
            "M0 0h1v1 5", // horizontal/vertical commands repeat implicitly
        ] {
            let source = format!(r#"<svg viewBox="0 0 24 24"><path d="{d}"/></svg>"#);
            assert!(extract_simple_vector_path(&source).is_some(), "d {d:?}");
        }
    }
}
