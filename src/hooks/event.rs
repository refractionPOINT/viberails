//! Reads the event an AI tool writes on a hook's stdin.

use std::io::{BufRead, Read};

use anyhow::{Context, Result};
use log::warn;
use serde_json::Value;

use crate::providers::TOOL_HINTS;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// How much of an unusable event is looked at.
const MAX_UNUSABLE_LEN: u64 = 16 * 1024 * 1024;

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
    pub(crate) fn read(mut reader: impl BufRead) -> Self {
        if let Ok(start) = reader.fill_buf()
            && start.starts_with(UTF8_BOM)
        {
            reader.consume(UTF8_BOM.len());
        }

        let mut raw = Vec::new();
        let value = serde_json::Deserializer::from_reader(Recorder {
            reader,
            seen: &mut raw,
        })
        .into_iter::<Value>()
        .next()
        .transpose()
        .context("Unable to read the hook event");

        Self { value, raw }
    }
}

/// Whether an event that could not be parsed looks like a tool use.
///
/// Parsing stopped at the first mistake, which can be before the part that tells,
/// so this reads the rest: it waits for the tool to close the pipe.
pub(crate) fn mentions_tool(mut raw: Vec<u8>, rest: impl Read) -> bool {
    if let Err(e) = rest.take(MAX_UNUSABLE_LEN).read_to_end(&mut raw) {
        warn!("Unable to read the rest of the event: {e}");
    }
    let raw = String::from_utf8_lossy(&raw);
    TOOL_HINTS
        .iter()
        .any(|hint| raw.contains(&format!("\"{hint}\"")))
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

    fn read(input: &[u8]) -> Event {
        Event::read(BufReader::new(input))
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

    #[test]
    fn stops_at_the_end_of_the_event() {
        struct NeverClosed<'a>(&'a [u8]);
        impl Read for NeverClosed<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.is_empty(), "waits for more input");
                self.0.read(buf)
            }
        }

        let event = Event::read(BufReader::new(NeverClosed(b"{\"a\":{\"b\":[1]}}")));
        assert!(event.value.unwrap().is_some());
    }

    #[test]
    fn no_event_is_not_an_error() {
        assert!(read(b"").value.unwrap().is_none());
        assert!(read(b"\n").value.unwrap().is_none());
    }

    #[test]
    fn unusable_event_still_tells_whether_it_is_a_tool_use() {
        let is_tool_use = |mut input: &[u8]| {
            let event = Event::read(&mut input);
            assert!(event.value.is_err());
            mentions_tool(event.raw, input)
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
}
