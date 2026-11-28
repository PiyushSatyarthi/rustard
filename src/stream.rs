//! Incremental parsers used while a model response is still streaming:
//! - `FieldStream` pulls a string field out of *incomplete* JSON (live code typing).
//! - `ThinkFilter` splits `<think>…</think>` reasoning out of plain content.

/// Incrementally decodes the string value of `"field": "..."` from a growing JSON buffer.
/// Each `feed` takes the whole buffer so far and returns only newly decoded text, so the
/// total work is linear in the buffer size.
pub struct FieldStream {
    key: String,
    pos: Option<usize>,
    pub value: String,
    pub done: bool,
}

impl FieldStream {
    pub fn new(field: &str) -> Self {
        Self { key: format!("\"{field}\""), pos: None, value: String::new(), done: false }
    }

    pub fn feed(&mut self, src: &str) -> String {
        if self.done {
            return String::new();
        }
        let start = match self.pos {
            Some(p) => p,
            None => match find_value_start(src, &self.key) {
                Some(p) => p,
                None => return String::new(),
            },
        };
        let b = src.as_bytes();
        let mut out = String::new();
        let mut i = start;
        while i < b.len() {
            match b[i] {
                b'"' => {
                    self.done = true;
                    i += 1;
                    break;
                }
                b'\\' => {
                    if i + 1 >= b.len() {
                        break; // incomplete escape: wait for more input
                    }
                    let simple = match b[i + 1] {
                        b'n' => Some('\n'),
                        b't' => Some('\t'),
                        b'r' => Some('\r'),
                        b'b' => Some('\u{8}'),
                        b'f' => Some('\u{c}'),
                        b'/' => Some('/'),
                        b'\\' => Some('\\'),
                        b'"' => Some('"'),
                        b'u' => None,
                        _ => Some('\u{FFFD}'),
                    };
                    if let Some(c) = simple {
                        out.push(c);
                        i += 2;
                        continue;
                    }
                    // \uXXXX, possibly a surrogate pair
                    let Some(cp) = hex4(b, i + 2) else {
                        if i + 6 > b.len() {
                            break;
                        }
                        out.push('\u{FFFD}');
                        i += 6;
                        continue;
                    };
                    if (0xD800..0xDC00).contains(&cp) {
                        if i + 12 > b.len() {
                            break;
                        }
                        if b[i + 6] == b'\\'
                            && b[i + 7] == b'u'
                            && let Some(lo) = hex4(b, i + 8).filter(|lo| (0xDC00..0xE000).contains(lo))
                        {
                            let c = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                            i += 12;
                            continue;
                        }
                        out.push('\u{FFFD}');
                        i += 6;
                        continue;
                    }
                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                    i += 6;
                }
                _ => {
                    let ch = src[i..].chars().next().unwrap();
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        self.pos = Some(i);
        self.value.push_str(&out);
        out
    }
}

fn hex4(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    if !s.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u32::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok()
}

/// Finds `"key"` followed by `:` and an opening quote; returns the index after the quote.
fn find_value_start(src: &str, key: &str) -> Option<usize> {
    let b = src.as_bytes();
    let mut from = 0;
    while let Some(off) = src[from..].find(key) {
        let mut i = from + off + key.len();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b':' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && b[i] == b'"' {
                return Some(i + 1);
            }
            if i >= b.len() {
                return None; // value not arrived yet
            }
        } else if i >= b.len() {
            return None;
        }
        from = from + off + 1;
    }
    None
}

/// Splits streamed text into (is_thinking, text) chunks, handling tags split across chunks.
#[derive(Default)]
pub struct ThinkFilter {
    buf: String,
    in_think: bool,
}

impl ThinkFilter {
    pub fn feed(&mut self, s: &str) -> Vec<(bool, String)> {
        self.buf.push_str(s);
        let mut out = vec![];
        loop {
            let tag = if self.in_think { "</think>" } else { "<think>" };
            if let Some(i) = self.buf.find(tag) {
                let before: String = self.buf[..i].to_string();
                if !before.is_empty() {
                    out.push((self.in_think, before));
                }
                self.buf.drain(..i + tag.len());
                self.in_think = !self.in_think;
                continue;
            }
            // Hold back a suffix that could be the start of the tag.
            let mut keep = 0;
            for k in (1..tag.len().min(self.buf.len() + 1)).rev() {
                let cut = self.buf.len() - k;
                if self.buf.is_char_boundary(cut) && tag.starts_with(&self.buf[cut..]) {
                    keep = k;
                    break;
                }
            }
            let emit_len = self.buf.len() - keep;
            if emit_len > 0 {
                out.push((self.in_think, self.buf[..emit_len].to_string()));
                self.buf.drain(..emit_len);
            }
            return out;
        }
    }

    pub fn flush(&mut self) -> Vec<(bool, String)> {
        if self.buf.is_empty() {
            return vec![];
        }
        vec![(self.in_think, std::mem::take(&mut self.buf))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_stream_incremental() {
        let full = r#"{"path": "a.rs", "content": "fn main() {\n    println!(\"hi é 😀\");\n}"}"#;
        let mut f = FieldStream::new("content");
        let mut got = String::new();
        for end in 1..=full.len() {
            if full.is_char_boundary(end) {
                got.push_str(&f.feed(&full[..end]));
            }
        }
        assert!(f.done);
        assert_eq!(got, "fn main() {\n    println!(\"hi é 😀\");\n}");
        assert_eq!(f.value, got);
    }

    #[test]
    fn field_stream_waits_for_key() {
        let mut f = FieldStream::new("path");
        assert_eq!(f.feed(r#"{"pa"#), "");
        assert_eq!(f.feed(r#"{"path":"#), "");
        assert_eq!(f.feed(r#"{"path": "src/ma"#), "src/ma");
        assert_eq!(f.feed(r#"{"path": "src/main.rs", "#), "in.rs");
        assert!(f.done);
    }

    #[test]
    fn think_filter_split_tags() {
        let mut t = ThinkFilter::default();
        let mut text = String::new();
        let mut think = String::new();
        for chunk in ["Hi <thi", "nk>plan", " it</th", "ink> done <", "b>"] {
            for (th, s) in t.feed(chunk) {
                if th { think.push_str(&s) } else { text.push_str(&s) }
            }
        }
        for (th, s) in t.flush() {
            if th { think.push_str(&s) } else { text.push_str(&s) }
        }
        assert_eq!(think, "plan it");
        assert_eq!(text, "Hi  done <b>");
    }
}
