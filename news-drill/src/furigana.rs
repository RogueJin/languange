//! Japanese furigana annotation via lindera (IPADIC, offline).
//! Produces <ruby>漢字<rt>かんじ</rt></ruby> markup for kanji tokens whose
//! reading differs from the surface form.
use lindera::dictionary::{load_embedded_dictionary, DictionaryKind};
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use std::borrow::Cow;
use std::sync::OnceLock;

fn segmenter() -> &'static Segmenter {
    static SEG: OnceLock<Segmenter> = OnceLock::new();
    SEG.get_or_init(|| {
        let dict = load_embedded_dictionary(DictionaryKind::IPADIC)
            .expect("embedded IPADIC must load");
        Segmenter::new(Mode::Normal, dict, None)
    })
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn kata_to_hira(s: &str) -> String {
    s.chars()
        .map(|c| {
            if ('\u{30a1}'..='\u{30f6}').contains(&c) {
                char::from_u32(c as u32 - 0x60).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

fn has_kanji(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// Wrap kanji tokens in <ruby> tags with hiragana readings.
pub fn annotate(text: &str) -> String {
    let tokens = match segmenter().segment(Cow::Borrowed(text)) {
        Ok(t) => t,
        Err(_) => return esc(text),
    };
    let mut out = String::with_capacity(text.len() * 2);
    for mut t in tokens {
        let surface = t.surface.as_ref().to_string();
        let details = t.details();
        let reading = details.get(7).copied().unwrap_or("");
        let hira = kata_to_hira(reading);
        if !hira.is_empty() && hira != surface && has_kanji(&surface) {
            out.push_str(&format!(
                "<ruby>{}<rt>{}</rt></ruby>",
                esc(&surface),
                esc(&hira)
            ));
        } else {
            out.push_str(&esc(&surface));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotates_kanji() {
        let h = annotate("風が強く吹いている");
        assert!(h.contains("<ruby>風<rt>かぜ</rt></ruby>"), "got: {h}");
        assert!(h.contains("<ruby>強く<rt>つよく</rt></ruby>"), "got: {h}");
    }

    #[test]
    fn kana_left_plain() {
        assert_eq!(annotate("これはペンです"), "これはペンです");
    }
}

