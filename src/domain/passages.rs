//! Passages of a text: the parts worth reading for a query, found without interpreting the
//! text. A passage is a run of whole lines under the nearest Markdown heading, so it can be
//! quoted, located (`start_line`..`end_line`) and checked against the original.

/// A passage is closed once it holds at least this many characters at a paragraph break.
const TARGET: usize = 600;
/// No passage is longer than this; a longer paragraph continues in the next passage.
pub const MAX_CHARS: usize = 1200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// The nearest Markdown heading above the passage, without its `#` marks.
    pub heading: Option<String>,
    /// 1-based, inclusive.
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

fn heading_of(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes)
        .then(|| t[hashes..].trim())
        .filter(|h| !h.is_empty())
}

/// Splits `content` into passages of at most [`MAX_CHARS`] characters. Every line of the
/// content is in exactly one passage; nothing is rewritten.
pub fn split(content: &str) -> Vec<Passage> {
    let mut out: Vec<Passage> = Vec::new();
    let mut heading: Option<String> = None;
    let mut current: Option<Passage> = None;

    fn flush(current: &mut Option<Passage>, out: &mut Vec<Passage>) {
        if let Some(p) = current.take() {
            if !p.text.trim().is_empty() {
                out.push(p);
            }
        }
    }

    for (i, line) in content.lines().enumerate() {
        let number = i + 1;
        if let Some(h) = heading_of(line) {
            flush(&mut current, &mut out);
            heading = Some(h.to_string());
        }
        // A line that would overflow starts a new passage; a single overlong line is cut.
        let mut rest = line;
        loop {
            let held = current.as_ref().map_or(0, |p| p.text.chars().count());
            let room = MAX_CHARS.saturating_sub(held + 1);
            if current.is_some() && rest.chars().count() > room {
                flush(&mut current, &mut out);
                continue;
            }
            let piece: String = rest.chars().take(MAX_CHARS).collect();
            let used = piece.len();
            let p = current.get_or_insert_with(|| Passage {
                heading: heading.clone(),
                start_line: number,
                end_line: number,
                text: String::new(),
            });
            if !p.text.is_empty() {
                p.text.push('\n');
            }
            p.text.push_str(&piece);
            p.end_line = number;
            rest = &rest[used..];
            if rest.is_empty() {
                break;
            }
            flush(&mut current, &mut out);
        }
        if line.trim().is_empty()
            && current.as_ref().is_some_and(|p| p.text.chars().count() >= TARGET)
        {
            flush(&mut current, &mut out);
        }
    }
    flush(&mut current, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_every_line_and_the_heading_in_force() {
        let text = "# Title\n\nintro line\n\n## Decision\n\nuse sqlite\nnot postgres\n";
        let passages = split(text);
        let joined: Vec<&str> = passages.iter().flat_map(|p| p.text.lines()).collect();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            assert!(joined.contains(&line), "lost line {line:?}");
        }
        let last = passages.last().unwrap();
        assert_eq!(last.heading.as_deref(), Some("Decision"));
        assert!(last.text.contains("use sqlite"));
        assert!((last.start_line, last.end_line) <= (8, 8));
    }

    #[test]
    fn bounds_a_passage_and_cuts_an_overlong_line() {
        let long = "word ".repeat(1000);
        let passages = split(&format!("{long}\nnext line\n"));
        assert!(passages.len() >= 4);
        assert!(passages.iter().all(|p| p.text.chars().count() <= MAX_CHARS));
        let total: usize = passages.iter().map(|p| p.text.replace('\n', "").len()).sum();
        assert_eq!(total, long.len() + "next line".len());
    }

    #[test]
    fn line_numbers_locate_the_text() {
        let text = "a\n\nb\nc\n\n";
        let p = split(text);
        for passage in &p {
            let lines: Vec<&str> = text.lines().collect();
            let found = lines[passage.start_line - 1..passage.end_line].join("\n");
            assert_eq!(found, passage.text);
        }
    }
}
