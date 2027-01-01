//! Reads the event an AI tool writes on a hook's stdin.

use std::{
    io::{BufRead, Read},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::providers::TOOL_HINTS;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// How much of an unusable event is looked at.
const MAX_UNUSABLE_LEN: usize = 16 * 1024 * 1024;

/// How long to wait for the rest of an unusable event. The tool may not close the
/// pipe before it has the answer.
const REST_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct Event {
    /// The event, or None when stdin was closed without one.
    pub(crate) value: Result<Option<Value>>,
    /// What was read, to have an idea of what an unusable event was.
    pub(crate) raw: Vec<u8>,
}

impl Event {
    /// Reads one JSON value, on one line or several.
    ///
    /// It stops at the end of the value, so it does not depend on the tool
    /// closing the pipe or ending the line.
    pub(crate) fn read(mut reader: impl BufRead + Send + 'static) -> Self {
        if let Ok(start) = reader.fill_buf()
            && start.starts_with(UTF8_BOM)
        {
            reader.consume(UTF8_BOM.len());
        }

        let mut raw = Vec::new();
        let value = parse(Recorder {
            reader: &mut reader,
            seen: &mut raw,
        });
        if value.is_ok() {
            return Self { value, raw };
        }

        // Parsing stopped at the first mistake, which can be before the part that
        // tells what the event is.
        read_rest(reader, &mut raw);
        let repaired = replace_lone_surrogates(&String::from_utf8_lossy(&raw));
        let value = parse(repaired.as_bytes()).or(value);
        Self { value, raw }
    }
}

/// Whether an event that could not be parsed looks like a tool use.
pub(crate) fn mentions_tool(raw: &[u8]) -> bool {
    let raw = String::from_utf8_lossy(raw);
    TOOL_HINTS
        .iter()
        .any(|hint| raw.contains(&format!("\"{hint}\"")))
}

fn parse(reader: impl Read) -> Result<Option<Value>> {
    serde_json::Deserializer::from_reader(reader)
        .into_iter::<Value>()
        .next()
        .transpose()
        .context("Unable to read the hook event")
}

/// Adds what is left to read, until the end, the limit or the timeout.
fn read_rest(mut reader: impl Read + Send + 'static, raw: &mut Vec<u8>) {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut chunk = vec![0; 8192];
        while let Ok(len @ 1..) = reader.read(&mut chunk) {
            let read = chunk.iter().take(len).copied().collect::<Vec<u8>>();
            if sender.send(read).is_err() {
                break;
            }
        }
    });

    let start = Instant::now();
    while raw.len() < MAX_UNUSABLE_LEN
        && let Ok(read) = receiver.recv_timeout(REST_TIMEOUT.saturating_sub(start.elapsed()))
    {
        raw.extend(read);
    }
}

/// Replaces the escapes of half a surrogate pair, such as `\ud83d` on its own.
///
/// JavaScript writes them and JSON parsers refuse them, so an agent could make the
/// event of any command unusable by adding one to it.
fn replace_lone_surrogates(json: &str) -> String {
    let unit = |escape: &str| {
        let hex = escape.strip_prefix("\\u")?.get(..4)?;
        u16::from_str_radix(hex, 16).ok()
    };

    let mut repaired = String::with_capacity(json.len());
    let mut rest = json;
    while let Some((before, escape)) = rest.find('\\').and_then(|at| rest.split_at_checked(at)) {
        repaired.push_str(before);

        let next = escape.get(6..).and_then(unit);
        let (len, is_lone) = match (unit(escape), next) {
            (Some(0xD800..=0xDBFF), Some(0xDC00..=0xDFFF)) => (12, false),
            (Some(0xD800..=0xDFFF), _) => (6, true),
            (Some(_), _) => (6, false),
            // Another escape, such as `\\`: two characters
            (None, _) => (escape.chars().take(2).map(char::len_utf8).sum(), false),
        };

        let (escape, after) = escape.split_at_checked(len).unwrap_or((escape, ""));
        repaired.push_str(if is_lone { "\\ufffd" } else { escape });
        rest = after;
    }
    repaired.push_str(rest);
    repaired
}

struct Recorder<'a, R> {
    reader: R,
    seen: &'a mut Vec<u8>,
}

impl<R: Read> Read for Recorder<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.reader.read(buf)?;
        self.seen.extend(buf.iter().take(len));
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    fn read(input: &'static [u8]) -> Event {
        Event::read(BufReader::new(input))
    }

    /// A pipe that the tool keeps open.
    struct NeverClosed(&'static [u8]);

    impl Read for NeverClosed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                thread::sleep(Duration::from_secs(60));
            }
            self.0.read(buf)
        }
    }

    #[test]
    fn reads_an_event_on_one_line_or_several() {
        for input in [
            &b"{\"tool_name\":\"Bash\"}"[..],
            b"{\"tool_name\":\"Bash\"}\n",
            b"\n{\r\n  \"tool_name\": \"Bash\"\r\n}\r\n",
            b"\xEF\xBB\xBF{\"tool_name\":\"Bash\"}",
        ] {
            let value = read(input).value.unwrap().unwrap();
            assert_eq!(value, serde_json::json!({ "tool_name": "Bash" }));
        }
    }

    /// A pipe that must not be read after the event.
    struct EndsWithTheEvent(&'static [u8]);

    impl Read for EndsWithTheEvent {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(!self.0.is_empty(), "waits for more input");
            self.0.read(buf)
        }
    }

    #[test]
    fn does_not_wait_for_the_pipe_to_close() {
        let event = Event::read(BufReader::new(EndsWithTheEvent(b"{\"a\":{\"b\":[1]}}")));
        assert!(event.value.unwrap().is_some());

        let start = Instant::now();
        let event = Event::read(BufReader::new(NeverClosed(
            b"{\"cwd\":\"C:\\Users\\jo\",\"tool_name\":\"Bash\"}",
        )));
        assert!(event.value.is_err());
        assert!(mentions_tool(&event.raw));
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn no_event_is_not_an_error() {
        assert!(read(b"").value.unwrap().is_none());
        assert!(read(b"\n").value.unwrap().is_none());
    }

    #[test]
    fn unusable_event_still_tells_whether_it_is_a_tool_use() {
        let is_tool_use = |input| {
            let event = read(input);
            assert!(event.value.is_err());
            mentions_tool(&event.raw)
        };

        assert!(is_tool_use(
            b"{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"rm"
        ));
        // The mistake is before the name of the tool
        assert!(is_tool_use(
            b"{\"cwd\":\"C:\\Users\\jo\",\n\"tool_name\":\"Bash\"}\n"
        ));
        assert!(!is_tool_use(b"{\"message\":\"uses \\\"tool_name\\\" in"));
        assert!(!is_tool_use(
            b"{\"cwd\":\"C:\\Users\\jo\",\"hook_event_name\":\"Stop\"}"
        ));
    }

    #[test]
    fn half_a_surrogate_pair_does_not_make_an_event_unusable() {
        for (command, expected) in [
            (r"rm x # \ud83d", "rm x # \u{fffd}"),
            (r"\ude00 rm x", "\u{fffd} rm x"),
            (r"\ud83d\ud83d\ude00", "\u{fffd}\u{1f600}"),
            (r"\ud83d\n\\ud83d \u00e9", "\u{fffd}\n\\ud83d \u{e9}"),
        ] {
            let input = format!(r#"{{"tool_input":{{"command":"{command}"}}}}"#);
            let event = Event::read(std::io::Cursor::new(input));
            let value = event.value.unwrap().unwrap();
            assert_eq!(value["tool_input"]["command"], expected, "{command}");
        }
    }
}
