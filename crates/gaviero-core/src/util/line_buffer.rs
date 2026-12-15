//! Splits a byte stream into text lines.
//!
//! Network chunks end anywhere, also inside a character. Bytes are kept until
//! their line is complete and decoded only then, so no character is ever cut.

#[derive(Debug, Default)]
pub(crate) struct LineBuffer {
    buf: Vec<u8>,
}

impl LineBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// The next complete line, without its newline and trimmed. `None` until
    /// more bytes arrive.
    pub(crate) fn next_line(&mut self) -> Option<String> {
        let end = self.buf.iter().position(|b| *b == b'\n')?;
        let line = decode(&self.buf[..end]);
        self.buf.drain(..=end);
        Some(line)
    }

    /// The last line of a stream that ended without a newline, if any.
    pub(crate) fn take_rest(&mut self) -> Option<String> {
        let rest = decode(&std::mem::take(&mut self.buf));
        (!rest.is_empty()).then_some(rest)
    }
}

fn decode(line: &[u8]) -> String {
    String::from_utf8_lossy(line).trim().to_string()
}

/// Answer one HTTP request on a local port with `parts`, each sent as a chunk
/// of its own after a short pause. Returns the server's base URL.
#[cfg(test)]
pub(crate) async fn serve_in_chunks(content_type: &'static str, parts: Vec<Vec<u8>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Detached on purpose: it ends with its one answer, or with the runtime.
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        // Read the whole request: closing with unread input resets the
        // connection.
        let mut request = Vec::new();
        let mut piece = [0u8; 4096];
        loop {
            let read = socket.read(&mut piece).await.unwrap();
            request.extend_from_slice(&piece[..read]);
            let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let Some(head) = text.find("\r\n\r\n") else {
                assert!(read > 0, "the client hung up early");
                continue;
            };
            let body: usize = text[..head]
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |n| n.trim().parse().unwrap());
            if request.len() >= head + 4 + body || read == 0 {
                break;
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\n\
             transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        for part in parts {
            let mut chunk = format!("{:x}\r\n", part.len()).into_bytes();
            chunk.extend_from_slice(&part);
            chunk.extend_from_slice(b"\r\n");
            socket.write_all(&chunk).await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // The client may have stopped reading once it had the final message.
        let _ = socket.write_all(b"0\r\n\r\n").await;
    });
    url
}

/// `text` as two chunks, cut inside its first `é`.
#[cfg(test)]
pub(crate) fn cut_inside_e_acute(text: &str) -> Vec<Vec<u8>> {
    let at = text.find('é').expect("the text holds an é") + 1;
    let bytes = text.as_bytes();
    vec![bytes[..at].to_vec(), bytes[at..].to_vec()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "añ\n日本\n🎉";

    fn lines(chunks: impl Iterator<Item = Vec<u8>>) -> Vec<String> {
        let mut buffer = LineBuffer::default();
        let mut lines = Vec::new();
        for chunk in chunks {
            buffer.push(&chunk);
            while let Some(line) = buffer.next_line() {
                lines.push(line);
            }
        }
        lines.extend(buffer.take_rest());
        lines
    }

    #[test]
    fn one_byte_at_a_time_gives_the_same_lines() {
        let expected = ["añ", "日本", "🎉"];
        assert_eq!(lines(std::iter::once(TEXT.as_bytes().to_vec())), expected);
        assert_eq!(lines(TEXT.bytes().map(|b| vec![b])), expected);
    }

    #[test]
    fn an_empty_line_is_a_line() {
        let mut buffer = LineBuffer::default();
        buffer.push(b"\n\r\na");
        assert_eq!(buffer.next_line().as_deref(), Some(""));
        assert_eq!(buffer.next_line().as_deref(), Some(""));
        assert_eq!(buffer.next_line(), None);
    }

    #[test]
    fn taking_the_rest_empties_the_buffer() {
        let mut buffer = LineBuffer::default();
        buffer.push(b" a ");
        assert_eq!(buffer.take_rest().as_deref(), Some("a"));
        assert_eq!(buffer.take_rest(), None);
        buffer.push(b"  ");
        assert_eq!(buffer.take_rest(), None);
    }
}
