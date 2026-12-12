//! Provider adapters behind the agent contract ([`crate::agent`]).
//!
//! Each adapter implements [`AgentProvider`](crate::agent::AgentProvider) and
//! [`AgentSession`](crate::agent::AgentSession) for one family of provider. An
//! adapter never builds a process by itself: the single launcher is
//! [`crate::transport::spawn::isolated_command`], and a guard test
//! (`tests/providers_spawn_guard.rs`) refuses any other spawn under this
//! directory.

#[cfg(feature = "provider-acp")]
pub mod acp;
pub mod claude_code;
#[cfg(feature = "provider-codex")]
pub mod codex;
#[cfg(feature = "provider-native")]
pub mod native;

/// Reading the lines of an adapter's child process, with a bound.
///
/// `tokio`'s `lines()` grows its buffer until it meets a line feed: a process
/// that prints a huge line, or one that never prints a line feed, makes the host
/// allocate without limit. [`lines::BoundedLines`] keeps at most
/// [`lines::MAX_LINE_BYTES`] of a line, **before** allocating: the moment a line
/// would pass the bound it reports [`lines::Line::TooLong`] (typed as `protocol`
/// by [`lines::too_long_error`]), drops what it held and discards the rest of
/// that line without storing it.
#[cfg(any(
    feature = "provider-native",
    feature = "provider-codex",
    feature = "provider-acp"
))]
pub(crate) mod lines {
    use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

    use crate::agent::ProviderError;

    /// Longest line accepted from a child process: 8 MiB (a large tool output or
    /// model message fits; a flood does not).
    pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

    /// Raw bytes kept from the start of a line that passed the bound: enough to read the
    /// `id` and the `result`/`error` key of a JSON-RPC answer written id-first
    /// (`{"id":2,"result":…`, as Codex writes it), never its content. The `head` text
    /// is that prefix decoded lossily: a prefix cut inside a multi-byte character may
    /// decode a little longer than this count, never from more raw bytes.
    pub(crate) const HEAD_BYTES: usize = 256;

    /// One line of the process, or the news that it was too long to be kept.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Line {
        /// A complete line, without its line feed (nor a carriage return).
        Text(String),
        /// The line passed the bound: nothing of it was kept but its first raw bytes
        /// (at most [`HEAD_BYTES`], never more than the bound), so that the answer
        /// to a pending request can still be told from a notification.
        TooLong {
            /// The start of the line, lossily decoded.
            head: String,
        },
    }

    /// The error a transport reports for [`Line::TooLong`]: `protocol`, no content.
    pub(crate) fn too_long_error() -> ProviderError {
        ProviderError::protocol(format!(
            "a line from the process passed {MAX_LINE_BYTES} bytes and was dropped"
        ))
    }

    /// The error a request gets when the line that answered it passed the bound:
    /// `protocol`, named after the request. Without it the request would wait for an
    /// answer that is already gone, until its timeout (measured: a Codex
    /// `thread/resume` answering 18.4 MiB of history ended in 30 silent seconds).
    pub(crate) fn too_long_answer_error(method: &str) -> ProviderError {
        ProviderError::protocol(format!(
            "the answer to `{method}` passed {MAX_LINE_BYTES} bytes and was dropped"
        ))
    }

    /// The integer `id` of the JSON-RPC **answer** whose line was dropped, read from
    /// its head. It is returned only when the head shows an answer: a top-level
    /// `result` or `error` key and no top-level `method` (a request of the peer carries
    /// an `id` of its own, in the peer's numbering, which must never fail a request of
    /// ours). `None` when the head does not start an object, when `id` is not an
    /// integer followed by a JSON delimiter (`12.5` is not `12`; a string id is never
    /// ours), when the only `id` sits inside a nested value, or when the head ends
    /// before the keys that tell an answer (an `id` written after a huge `result`, a
    /// key spelled with escapes: the request then falls back on its timeout).
    pub(crate) fn response_id_in_head(head: &str) -> Option<i64> {
        let bytes = head.as_bytes();
        let mut index = bytes.iter().position(|byte| !byte.is_ascii_whitespace())?;
        if bytes[index] != b'{' {
            return None;
        }
        index += 1;
        let mut depth = 1usize;
        // The key just read at depth 1, when the next token is its value.
        let mut key: Option<&str> = None;
        let mut expecting_value = false;
        let mut id: Option<i64> = None;
        let (mut answer, mut request) = (false, false);
        while index < bytes.len() {
            match bytes[index] {
                b'"' => {
                    let start = index + 1;
                    let mut end = start;
                    while end < bytes.len() && bytes[end] != b'"' {
                        if bytes[end] == b'\\' {
                            end += 1;
                        }
                        end += 1;
                    }
                    if end >= bytes.len() {
                        // The head was cut inside this string.
                        break;
                    }
                    if depth == 1 && !expecting_value {
                        key = std::str::from_utf8(&bytes[start..end]).ok();
                    }
                    index = end + 1;
                },
                b':' if depth == 1 => {
                    expecting_value = true;
                    index += 1;
                    match key {
                        Some("result" | "error") => answer = true,
                        Some("method") => request = true,
                        Some("id") => {
                            // `index` follows an ASCII `:`: a character boundary.
                            let digits = head[index..].trim_start();
                            let end = digits
                                .char_indices()
                                .find(|(position, c)| {
                                    !(c.is_ascii_digit() || (*position == 0 && *c == '-'))
                                })
                                .map_or(digits.len(), |(position, _)| position);
                            // A number must be followed by a JSON delimiter: a head cut
                            // inside it, or `12.5`/`1e3`, is not an integer id.
                            let delimited = digits[end..]
                                .chars()
                                .next()
                                .is_some_and(|c| c == ',' || c == '}' || c.is_whitespace());
                            id = if end > 0 && delimited {
                                digits[..end].parse().ok()
                            } else {
                                None
                            };
                        },
                        _ => {},
                    }
                },
                b',' if depth == 1 => {
                    expecting_value = false;
                    key = None;
                    index += 1;
                },
                b'{' | b'[' => {
                    depth += 1;
                    index += 1;
                },
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                    index += 1;
                },
                _ => index += 1,
            }
        }
        if answer && !request { id } else { None }
    }

    /// A line reader that never holds more than `max` bytes of a line.
    pub(crate) struct BoundedLines<R> {
        reader: BufReader<R>,
        line: Vec<u8>,
        max: usize,
        /// The rest of an over-long line is being thrown away.
        discarding: bool,
    }

    impl<R: AsyncRead + Unpin> BoundedLines<R> {
        /// Reads `reader` with the standard bound.
        pub(crate) fn new(reader: R) -> Self {
            Self::with_limit(reader, MAX_LINE_BYTES)
        }

        /// Reads `reader`, keeping at most `max` bytes of a line.
        pub(crate) fn with_limit(reader: R, max: usize) -> Self {
            Self {
                reader: BufReader::new(reader),
                line: Vec::new(),
                max,
                discarding: false,
            }
        }

        /// Bytes of the current line held right now (never more than the bound).
        #[cfg(test)]
        pub(crate) fn held(&self) -> usize {
            self.line.len()
        }

        /// The next line; `None` at the end of the stream.
        pub(crate) async fn next_line(&mut self) -> std::io::Result<Option<Line>> {
            loop {
                let available = self.reader.fill_buf().await?;
                if available.is_empty() {
                    // End of stream: a last line without a line feed still counts.
                    if std::mem::take(&mut self.discarding) || self.line.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(self.finish_line()));
                }
                let (length, ended) = match available.iter().position(|byte| *byte == b'\n') {
                    Some(index) => (index, true),
                    None => (available.len(), false),
                };
                let consumed = length + usize::from(ended);
                if self.discarding {
                    self.reader.consume(consumed);
                    self.discarding = !ended;
                    continue;
                }
                if self.line.len() + length > self.max {
                    // Checked before copying: nothing past the bound is ever held. The
                    // head is taken from what is held and from the buffer, within the
                    // same bound.
                    let keep = HEAD_BYTES.min(self.max);
                    let head: Vec<u8> = self
                        .line
                        .iter()
                        .chain(available[..length].iter())
                        .take(keep)
                        .copied()
                        .collect();
                    self.line = Vec::new();
                    self.discarding = !ended;
                    self.reader.consume(consumed);
                    return Ok(Some(Line::TooLong {
                        head: String::from_utf8_lossy(&head).into_owned(),
                    }));
                }
                self.line.extend_from_slice(&available[..length]);
                self.reader.consume(consumed);
                if ended {
                    return Ok(Some(self.finish_line()));
                }
            }
        }

        fn finish_line(&mut self) -> Line {
            let mut bytes = std::mem::take(&mut self.line);
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            Line::Text(String::from_utf8_lossy(&bytes).into_owned())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll};

        use tokio::io::ReadBuf;

        use super::*;

        /// An endless stream of `a`, with no line feed, that counts what was read.
        struct Endless(Arc<AtomicUsize>);

        impl AsyncRead for Endless {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let room = buf.remaining();
                buf.put_slice(&vec![b'a'; room]);
                self.0.fetch_add(room, Ordering::SeqCst);
                Poll::Ready(Ok(()))
            }
        }

        #[tokio::test]
        async fn a_line_without_end_is_cut_at_the_bound_before_it_is_stored() {
            let read = Arc::new(AtomicUsize::new(0));
            let mut lines = BoundedLines::with_limit(Endless(Arc::clone(&read)), 1024);
            let first = lines.next_line().await.unwrap();
            let Some(Line::TooLong { head }) = first else {
                panic!("expected the endless line to be dropped, got {first:?}");
            };
            assert_eq!(
                head,
                "a".repeat(HEAD_BYTES),
                "the head is kept, nothing more"
            );
            assert!(lines.held() <= 1024, "held {}", lines.held());
            // The reader stopped right after the bound: one buffer past it at most,
            // not the gigabytes an endless stream would have cost.
            let consumed = read.load(Ordering::SeqCst);
            assert!(consumed <= 1024 + 2 * 8 * 1024, "read {consumed} bytes");
            assert_eq!(too_long_error().kind(), "protocol");
        }

        #[tokio::test]
        async fn an_over_long_line_is_dropped_and_the_next_ones_are_read() {
            let text = format!("{}\nok\r\nlast", "x".repeat(50));
            let mut lines = BoundedLines::with_limit(text.as_bytes(), 10);
            // The head never exceeds the bound, even when the bound is below HEAD_BYTES.
            assert_eq!(
                lines.next_line().await.unwrap(),
                Some(Line::TooLong {
                    head: "x".repeat(10)
                })
            );
            assert_eq!(
                lines.next_line().await.unwrap(),
                Some(Line::Text("ok".into()))
            );
            // A last line without a line feed is still a line.
            assert_eq!(
                lines.next_line().await.unwrap(),
                Some(Line::Text("last".into()))
            );
            assert_eq!(lines.next_line().await.unwrap(), None);
        }

        #[tokio::test]
        async fn a_line_at_the_bound_is_kept_and_an_unfinished_over_long_one_ends_quietly() {
            let exact = "y".repeat(10);
            let input = format!("{exact}\n{}", "z".repeat(11));
            let mut lines = BoundedLines::with_limit(input.as_bytes(), 10);
            assert_eq!(lines.next_line().await.unwrap(), Some(Line::Text(exact)));
            assert_eq!(
                lines.next_line().await.unwrap(),
                Some(Line::TooLong {
                    head: "z".repeat(10)
                })
            );
            assert_eq!(lines.next_line().await.unwrap(), None);
        }

        #[test]
        fn the_id_of_a_dropped_answer_is_read_from_its_head_and_only_there() {
            // Codex writes the id first (measured on 0.174.0).
            assert_eq!(
                response_id_in_head(r#"{"id":2,"result":{"thread":{"id":"01a2"#),
                Some(2)
            );
            assert_eq!(
                response_id_in_head(r#" {"jsonrpc":"2.0","id":17,"result":[1,"#),
                Some(17)
            );
            assert_eq!(
                response_id_in_head(r#"{"id": -3 ,"error":{"code":-32000"#),
                Some(-3)
            );
            // The id after another top-level member is still the answer's.
            assert_eq!(
                response_id_in_head(r#"{"a":{"b":[1,{"id":1}]},"id":9,"result":{"x":"#),
                Some(9)
            );
            // A nested id is somebody else's.
            assert_eq!(
                response_id_in_head(r#"{"jsonrpc":"2.0","result":{"id":5,"text":"#),
                None
            );
            // A REQUEST or notification of the peer carries an id in the peer's own
            // numbering: it must never fail a request of ours.
            assert_eq!(
                response_id_in_head(r#"{"jsonrpc":"2.0","id":1,"method":"x","params":{"text":"#),
                None
            );
            assert_eq!(
                response_id_in_head(r#"{"method":"x","params":{},"id":4,"result":1,"#),
                None
            );
            // `12.5`, `1e3` and a head cut inside the number are not integer ids.
            assert_eq!(response_id_in_head(r#"{"id":12.5,"result":"x"#), None);
            assert_eq!(response_id_in_head(r#"{"id":1e3,"result":"x"#), None);
            assert_eq!(response_id_in_head(r#"{"id":12"#), None);
            assert_eq!(response_id_in_head(r#"{"result":"x","id":12"#), None);
            // A string id is never one of ours.
            assert_eq!(response_id_in_head(r#"{"id":"srv_7","result":{}"#), None);
            // No answer key in the head (id after a huge result, or nothing yet).
            assert_eq!(
                response_id_in_head(r#"{"id":3,"jsonrpc":"2.0","foo":"#),
                None
            );
            assert_eq!(
                response_id_in_head(r#"{"jsonrpc":"2.0","method":"a very long met"#),
                None
            );
            // Not an object, or an object already closed before any id.
            assert_eq!(response_id_in_head("aaaaaaaa"), None);
            assert_eq!(response_id_in_head(r#"{"a":1}"#), None);
            assert_eq!(response_id_in_head(""), None);
        }
    }
}
