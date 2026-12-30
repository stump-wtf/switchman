// The SSE response half of the chat adapter
//
// A streamed `POST /v1/chat/completions` answer is a series of SSE frames.
// This file holds the two pure pieces that read it. The splitter takes the
// bytes as the network hands them over, cut anywhere, and gives back whole
// frames in their original bytes, because the client must receive them
// unchanged. The classifier reads one frame, and the HTTP status alone, into
// one of the seven frame kinds and the effect SPEC-0005 fixes for it, which
// is where the attempt commits.
//
// Nothing here logs, allocates beyond one capped frame buffer or keeps any
// text of a message. An error names a frame by its kind and its index, never
// by its bytes.
//
// @joestump 12/29/2026 - Added for issue #22: the frame splitter and the
//   frame classifier, with the usage reading shared by streamed and
//   non-streamed answers.

use std::fmt;

use serde_json::Value;

use super::{Effect, Reading, Usage};

/// The largest frame the splitter holds while it waits for the frame's
/// end. A delta is a few tokens, so a frame of a megabyte without an end is
/// a backend that is not speaking SSE, and reading it fails the attempt
/// instead of filling memory. Sized for the rare large frame: a tool call
/// whose arguments carry a data URL, or a non-streamed JSON body a backend
/// sent with `text/event-stream` headers.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// The seven kinds of frame, each with one fixed effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A delta with text, reasoning text included. Commits.
    ContentDelta,
    /// A delta with a tool call or a fragment of its arguments. Commits.
    ToolCallDelta,
    /// A delta with a role, an empty string or metadata such as
    /// `finish_reason`, and no content. Neutral.
    RoleOnly,
    /// An SSE comment line, or a frame with no data. Neutral.
    Keepalive,
    /// A `usage` object and no delta. Neutral.
    UsageChunk,
    /// An `error` object, or a frame that does not parse. Fails.
    Error,
    /// `data: [DONE]`. Ends.
    End,
}

impl Kind {
    /// The kind as a log field spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::ContentDelta => "content_delta",
            Kind::ToolCallDelta => "tool_call_delta",
            Kind::RoleOnly => "role_only",
            Kind::Keepalive => "keepalive",
            Kind::UsageChunk => "usage_chunk",
            Kind::Error => "error",
            Kind::End => "end",
        }
    }

    /// The effect the kind always has.
    pub fn effect(self) -> Effect {
        match self {
            Kind::ContentDelta | Kind::ToolCallDelta => Effect::Commit,
            Kind::RoleOnly | Kind::Keepalive | Kind::UsageChunk => Effect::Neutral,
            Kind::Error => Effect::Fail,
            Kind::End => Effect::End,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One frame is longer than the limit. It carries the
/// frame's index and size and never its bytes: a frame is message content.
// Governing: SPEC-0005 REQ "Error Handling Standards"
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTooLarge {
    /// How many frames the splitter gave back before this one.
    pub index: usize,
    /// The bytes held when the limit was reached.
    pub size: usize,
    /// The limit that was crossed.
    pub limit: usize,
}

impl fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "frame {} reached {} bytes, over the limit of {}",
            self.index, self.size, self.limit
        )
    }
}

impl std::error::Error for FrameTooLarge {}

/// Splits a byte stream into SSE frames. Feed it chunks as they arrive and
/// it gives back the frames that ended, bytes unchanged, each with its
/// terminating blank line. A frame ends at an empty line, so `\n\n` and
/// `\r\n\r\n` both end one, and so does the rarer lone `\r`. A chunk may end
/// in the middle of a frame, a line or a UTF-8 character: nothing is read
/// until the frame's end arrives.
// Governing: SPEC-0005 REQ "SSE Response Parsing"
#[derive(Debug)]
pub struct Splitter {
    buffer: Vec<u8>,
    limit: usize,
    /// The frames given back so far.
    index: usize,
}

impl Splitter {
    /// A splitter that holds at most `limit` bytes of one frame.
    pub fn new(limit: usize) -> Self {
        Self {
            buffer: Vec::new(),
            limit: limit.max(1),
            index: 0,
        }
    }

    /// A splitter with the default limit.
    pub fn with_default_limit() -> Self {
        Self::new(DEFAULT_MAX_FRAME_BYTES)
    }

    /// Adds a chunk and returns every frame it completed. A frame is held
    /// to the limit whether its end has arrived or not. On `FrameTooLarge`
    /// the frames completed by the same chunk are dropped with it and the
    /// splitter must not be used again: the attempt has failed.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, FrameTooLarge> {
        self.buffer.extend_from_slice(chunk);
        self.take(false)
    }

    /// Ends the stream and returns a last frame that had no terminating
    /// blank line, if the stream ended on one. A stream that ends exactly on
    /// a blank line returns `None`.
    pub fn finish(&mut self) -> Result<Option<Vec<u8>>, FrameTooLarge> {
        let last = self.take(true)?;
        Ok(last.into_iter().next())
    }

    /// The frames whose end is in the buffer. With `eof`, a line still being
    /// written is complete and the rest of the buffer is a frame.
    fn take(&mut self, eof: bool) -> Result<Vec<Vec<u8>>, FrameTooLarge> {
        let mut frames = Vec::new();
        // Where the frame being read starts, and where a line being read starts.
        let mut start = 0;
        let mut pos = 0;
        while let Some(end) = line_end(&self.buffer, pos, eof) {
            // A line with nothing in it, `\n` or `\r\n`, ends the frame.
            let blank = end - pos == 1 || (end - pos == 2 && self.buffer[pos] == b'\r');
            pos = end;
            if blank {
                frames.push(self.buffer[start..pos].to_vec());
                start = pos;
            }
        }
        if let Some((seen, frame)) = frames
            .iter()
            .enumerate()
            .find(|(_, f)| f.len() > self.limit)
        {
            self.buffer.clear();
            return Err(FrameTooLarge {
                index: self.index + seen,
                size: frame.len(),
                limit: self.limit,
            });
        }
        let rest = self.buffer.len() - start;
        if rest > self.limit {
            self.buffer.clear();
            return Err(FrameTooLarge {
                index: self.index + frames.len(),
                size: rest,
                limit: self.limit,
            });
        }
        if eof && rest > 0 {
            frames.push(self.buffer[start..].to_vec());
        }
        if eof && rest > 0 {
            start = self.buffer.len();
        }
        if start > 0 {
            self.buffer.drain(..start);
        }
        self.index += frames.len();
        Ok(frames)
    }
}

/// Where the line that starts at `pos` ends: one past its line break.
/// `None` while the line is not ended, unless `eof` makes the end of the
/// buffer the end of the line.
fn line_end(buffer: &[u8], pos: usize, eof: bool) -> Option<usize> {
    let offset = buffer[pos..]
        .iter()
        .position(|b| *b == b'\n' || *b == b'\r')?;
    let end = pos + offset + 1;
    match buffer[pos + offset] {
        // `\r` at the end of the buffer may be the first half of `\r\n`.
        b'\r' if end == buffer.len() && !eof => None,
        b'\r' if buffer.get(end) == Some(&b'\n') => Some(end + 1),
        _ => Some(end),
    }
}

/// Every frame of a whole stream, for a response already in hand. The
/// frames are the ones `Splitter` gives back for the stream's bytes, last
/// tail included.
#[cfg(test)]
pub fn split(stream: &[u8], limit: usize) -> Result<Vec<Vec<u8>>, FrameTooLarge> {
    let mut splitter = Splitter::new(limit);
    let mut frames = splitter.push(stream)?;
    if let Some(last) = splitter.finish()? {
        frames.push(last);
    }
    Ok(frames)
}

/// The kind of one frame, from its bytes alone.
// Governing: ADR-0002, SPEC-0005 REQ "SSE Response Parsing"
#[cfg(test)]
pub fn kind(frame: &[u8]) -> Kind {
    kind_of(data(frame).as_deref())
}

/// The kind of one frame from its `data` payload. The order of the reads is
/// the order of the rule: the error first, because a backend that reports
/// one mid-stream may still fill in the other fields, then the delta, then
/// the usage.
fn kind_of(data: Option<&str>) -> Kind {
    let Some(data) = data else {
        return Kind::Keepalive;
    };
    // `data:` with nothing after it holds the connection open.
    if data.trim().is_empty() {
        return Kind::Keepalive;
    }
    if data.trim() == "[DONE]" {
        return Kind::End;
    }
    let Ok(chunk) = serde_json::from_str::<Value>(data) else {
        return Kind::Error;
    };
    // A chunk is a JSON object, whose `choices`, if it has them, is an array.
    if !chunk.is_object()
        || chunk
            .get("choices")
            .is_some_and(|c| !c.is_null() && !c.is_array())
    {
        return Kind::Error;
    }
    if chunk.get("error").is_some_and(|e| !e.is_null()) {
        return Kind::Error;
    }
    if let Some(kind) = delta_kind(&chunk) {
        return kind;
    }
    if reported_usage(&chunk).is_some() {
        return Kind::UsageChunk;
    }
    // An object with nothing switchman reads, such as a backend's timings.
    Kind::RoleOnly
}

/// The `data` lines of one frame, joined with a newline as the SSE spec
/// dispatches them. `None` for a frame with no `data` line: a comment line,
/// or nothing but blank lines. Bytes that are not UTF-8 read as the
/// replacement character, so the JSON parse fails on them.
fn data(frame: &[u8]) -> Option<String> {
    let lossy = String::from_utf8_lossy(frame);
    // The SSE spec ignores a byte order mark at the start of the stream:
    // it rides the stream's first line, which is this frame's first when
    // the frame is the first. The frame keeps its bytes for the client.
    let text = lossy.strip_prefix('\u{FEFF}').unwrap_or(&lossy);
    let mut lines: Vec<&str> = Vec::new();
    for line in text.split(['\n', '\r']) {
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        lines.push(value.strip_prefix(' ').unwrap_or(value));
    }
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

/// The kind of the first delta in the frame that carries something, or
/// `RoleOnly` when every delta is empty. `None` when no choice has a delta.
fn delta_kind(chunk: &Value) -> Option<Kind> {
    let mut saw_delta = false;
    for choice in chunk.get("choices")?.as_array()? {
        let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
            continue;
        };
        saw_delta = true;
        let has_text = |key: &str| {
            delta
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        };
        if has_text("content") || has_text("reasoning_content") || has_text("reasoning") {
            return Some(Kind::ContentDelta);
        }
        if delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
        {
            return Some(Kind::ToolCallDelta);
        }
    }
    saw_delta.then_some(Kind::RoleOnly)
}

/// Reads one frame: the status table of a non-`2xx` answer first, then the
/// frame's kind. Usage is read from any successful frame, whatever its
/// kind: a frame that carries both a delta and `usage` is classified by its
/// delta and its usage is still recorded.
// Governing: ADR-0002, SPEC-0005 REQ "SSE Response Parsing", REQ "Chat Error Statuses", REQ "Usage Recorded Exactly When Present"
pub fn read_frame(status: u16, frame: &[u8]) -> Reading {
    if let Some(effect) = error_effect(status) {
        return Reading::new(effect);
    }
    let data = data(frame);
    let mut reading = Reading::new(kind_of(data.as_deref()).effect());
    reading.usage = data
        .as_deref()
        .and_then(|data| serde_json::from_str::<Value>(data).ok())
        .as_ref()
        .and_then(reported_usage);
    reading
}

/// The body of a response that is not streamed. A successful body commits
/// on its first byte, so only the usage is read, and only when the backend
/// reported one: it is never estimated. A non-`2xx` status is read by the
/// same table as a frame.
// Governing: ADR-0002, SPEC-0005 REQ "Response Effects", REQ "Chat Error Statuses", REQ "Usage Recorded Exactly When Present"
pub fn read_body(status: u16, body: &[u8]) -> Reading {
    if let Some(effect) = error_effect(status) {
        return Reading::new(effect);
    }
    let mut reading = Reading::new(Effect::Commit);
    reading.usage = serde_json::from_slice::<Value>(body)
        .ok()
        .as_ref()
        .and_then(reported_usage);
    reading
}

/// The effect of a status that is not `2xx`: `400`, `413` and `422` say the
/// request is wrong everywhere and are the backend's answer, which reaches
/// the client unchanged. Any other, `3xx`, `401`, `404`, `429` and `5xx`
/// included, says something about the backend, and the attempt fails over.
/// `None` for a success.
// Governing: SPEC-0005 REQ "Chat Error Statuses"
fn error_effect(status: u16) -> Option<Effect> {
    match status {
        400 | 413 | 422 => Some(Effect::Answer),
        200..=299 => None,
        _ => Some(Effect::Fail),
    }
}

/// The usage of a chunk or a body, exactly as reported. `None` when there
/// is no `usage` object, when it is `null` (local servers send that on
/// every chunk but the last) or when it names no token count. The three
/// counts are the ones `Usage` holds; the `cached_tokens` and
/// `reasoning_tokens` breakdowns land with #26.
// Governing: SPEC-0005 REQ "Usage Recorded Exactly When Present"
fn reported_usage(chunk: &Value) -> Option<Usage> {
    let usage = chunk.get("usage")?.as_object()?;
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let (prompt_tokens, completion_tokens, total_tokens) = (
        count("prompt_tokens"),
        count("completion_tokens"),
        count("total_tokens"),
    );
    if prompt_tokens.is_none() && completion_tokens.is_none() && total_tokens.is_none() {
        return None;
    }
    Some(Usage {
        prompt_tokens: prompt_tokens.unwrap_or(0),
        completion_tokens: completion_tokens.unwrap_or(0),
        total_tokens: total_tokens.unwrap_or(0),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The stream two local models sent on 2026-12-26, as issue #22
    /// records it. Its effects are neutral, commit, commit, neutral,
    /// neutral with usage, end.
    pub(crate) const STREAM: &[u8] = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"The\",\"reasoning\":\"The\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"Paris\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"timings\":{\"prompt_n\":163}}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":163,\"completion_tokens\":47,\"total_tokens\":210,\"prompt_tokens_details\":{\"cached_tokens\":0},\"completion_tokens_details\":{\"reasoning_tokens\":21}},\"timings\":{\"prompt_n\":163}}\n\n\
data: [DONE]\n\n";

    const USAGE: Option<Usage> = Some(Usage {
        prompt_tokens: 163,
        completion_tokens: 47,
        total_tokens: 210,
    });

    /// The readings of every frame, as the issue expects them.
    pub(crate) fn expected() -> Vec<Reading> {
        let mut usage = Reading::new(Effect::Neutral);
        usage.usage = USAGE;
        vec![
            Reading::new(Effect::Neutral),
            Reading::new(Effect::Commit),
            Reading::new(Effect::Commit),
            Reading::new(Effect::Neutral),
            usage,
            Reading::new(Effect::End),
        ]
    }

    /// Reads a stream cut into chunks, failing on any frame error.
    pub(crate) fn read(chunks: &[&[u8]]) -> (Vec<Vec<u8>>, Vec<Reading>) {
        read_limited(chunks, DEFAULT_MAX_FRAME_BYTES).unwrap()
    }

    fn read_limited(
        chunks: &[&[u8]],
        limit: usize,
    ) -> Result<(Vec<Vec<u8>>, Vec<Reading>), FrameTooLarge> {
        let mut splitter = Splitter::new(limit);
        let mut frames = Vec::new();
        for chunk in chunks {
            frames.extend(splitter.push(chunk)?);
        }
        frames.extend(splitter.finish()?);
        let readings = frames.iter().map(|f| read_frame(200, f)).collect();
        Ok((frames, readings))
    }

    /// A stream of whole frames, cut at each byte in `cuts`.
    fn cut_at<'a>(stream: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for cut in cuts {
            chunks.push(&stream[start..*cut]);
            start = *cut;
        }
        chunks.push(&stream[start..]);
        chunks
    }

    /// The fixture's frames as byte lengths, cut by `split`.
    fn fixture_frames() -> Vec<Vec<u8>> {
        split(STREAM, DEFAULT_MAX_FRAME_BYTES).unwrap()
    }

    #[test]
    fn the_fixture_reads_neutral_commit_commit_neutral_usage_end() {
        let (frames, readings) = read(&[STREAM]);
        assert_eq!(frames.len(), 6);
        assert_eq!(readings, expected(), "{readings:?}");
        assert_eq!(
            frames,
            fixture_frames(),
            "cut as the whole-stream split cuts it"
        );
        assert_eq!(
            frames.iter().map(|f| kind(f)).collect::<Vec<_>>(),
            vec![
                Kind::RoleOnly,
                Kind::ContentDelta,
                Kind::ToolCallDelta,
                Kind::RoleOnly,
                Kind::UsageChunk,
                Kind::End
            ]
        );
        // Each frame is its own original slice, blank line included.
        let mut offset = 0;
        for frame in &frames {
            assert_eq!(frame.as_slice(), &STREAM[offset..offset + frame.len()]);
            offset += frame.len();
        }
        assert_eq!(offset, STREAM.len());
    }

    #[test]
    fn every_two_chunk_split_of_the_fixture_reads_the_same() {
        let (want_frames, want) = read(&[STREAM]);
        for cut in 0..=STREAM.len() {
            let (frames, readings) = read(&cut_at(STREAM, &[cut]));
            assert_eq!(frames, want_frames, "cut at {cut}");
            assert_eq!(readings, want, "cut at {cut}");
        }
    }

    #[test]
    fn every_three_chunk_split_of_the_fixture_reads_the_same() {
        let (want_frames, want) = read(&[STREAM]);
        let len = STREAM.len();
        for a in 0..=len {
            for b in a..=len {
                let (frames, readings) = read(&cut_at(STREAM, &[a, b]));
                assert_eq!(frames, want_frames, "cut at {a} and {b}");
                assert_eq!(readings, want, "cut at {a} and {b}");
            }
        }
    }

    #[test]
    fn many_random_chunkings_of_the_fixture_read_the_same() {
        let (want_frames, want) = read(&[STREAM]);
        // A small deterministic generator, so a failure repeats.
        let mut state = 0x22_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..2000 {
            let mut cuts: Vec<usize> = (0..40)
                .map(|_| (next() % (STREAM.len() as u64 + 1)) as usize)
                .collect();
            cuts.sort_unstable();
            cuts.dedup();
            let (frames, readings) = read(&cut_at(STREAM, &cuts));
            assert_eq!(frames, want_frames, "case {case}: cuts {cuts:?}");
            assert_eq!(readings, want, "case {case}: cuts {cuts:?}");
        }
    }

    #[test]
    fn a_frame_is_terminated_by_crlf_too() {
        let first = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\r\n\r\n";
        let second = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\r\n\r\n";
        let third = b"data: [DONE]\r\n\r\n";
        let stream = [first.as_slice(), second, third].concat();
        for cut in 0..=stream.len() {
            let (frames, readings) = read(&cut_at(&stream, &[cut]));
            assert_eq!(
                frames,
                vec![first.to_vec(), second.to_vec(), third.to_vec()],
                "cut at {cut}"
            );
            let effects: Vec<Effect> = readings.iter().map(|r| r.effect).collect();
            assert_eq!(
                effects,
                vec![Effect::Neutral, Effect::Commit, Effect::End],
                "cut at {cut}"
            );
        }
        // A lone `\r` ends a line too.
        let lone = b"data: [DONE]\r\r";
        assert_eq!(split(lone, 1024).unwrap(), vec![lone.to_vec()]);
    }

    #[test]
    fn a_chunk_that_ends_inside_a_utf8_character_commits_the_whole_frame() {
        // The delta is `résumé`, whose `é` is two bytes.
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"résumé\"}}]}\n\n";
        let stream = format!("{frame}data: [DONE]\n\n");
        let bytes = stream.as_bytes();
        assert_eq!(kind(frame.as_bytes()), Kind::ContentDelta);
        // Every byte of the two `é`, as a chunk edge.
        let accents: Vec<usize> = bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == 0xC3 || **b == 0xA9)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(accents.len(), 4);
        for cut in accents {
            let (frames, readings) = read(&cut_at(bytes, &[cut, cut + 1]));
            assert_eq!(frames[0], frame.as_bytes(), "cut at {cut}");
            assert_eq!(readings[0], Reading::new(Effect::Commit), "cut at {cut}");
            assert_eq!(readings[1].effect, Effect::End, "cut at {cut}");
        }
        // And a frame that is not UTF-8 at all does not parse, so it fails.
        let broken = b"data: \"\xff\xfe\"\n\n";
        assert_eq!(read_frame(200, broken).effect, Effect::Fail);
    }

    #[test]
    fn keepalive_frames_are_comment_lines_and_empty_data() {
        // frame, want
        let cases: [(&[u8], Kind); 5] = [
            (b": keepalive\n\n", Kind::Keepalive),
            (b":\n\n", Kind::Keepalive),
            (b"data: \n\n", Kind::Keepalive),
            (b"data:\n\n", Kind::Keepalive),
            (b"event: ping\ndata: \n\n", Kind::Keepalive),
        ];
        for (frame, want) in cases {
            assert_eq!(
                read_frame(200, frame),
                Reading::new(Effect::Neutral),
                "{frame:?}"
            );
            let split_frames = split(frame, 1024).unwrap();
            assert_eq!(split_frames, vec![frame.to_vec()], "{frame:?}");
            assert_eq!(kind(frame), want, "{frame:?}");
        }
        // Two blank lines with nothing between them are two empty frames,
        // each kept: the client receives the stream's every byte.
        assert_eq!(
            split(b"\n\n", 1024).unwrap(),
            vec![b"\n".to_vec(), b"\n".to_vec()]
        );
        assert_eq!(kind(b"\n"), Kind::Keepalive);
        assert_eq!(read_frame(200, b"\n").effect, Effect::Neutral);
        // The comment sits between two frames and holds the connection open.
        let stream = b"role\n\n: keepalive\n\ndata: [DONE]\n\n";
        let frames = split(stream, 1024).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(kind(&frames[1]), Kind::Keepalive);
    }

    #[test]
    fn a_frame_with_a_delta_and_usage_is_classified_by_the_delta_and_records_the_usage() {
        let frames = [
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6}}\n\n".as_slice(),
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":0,\"total_tokens\":5}}\n\n".as_slice(),
        ];
        // frame, kind, effect
        let cases = [
            (frames[0], Kind::ContentDelta, Effect::Commit),
            (frames[1], Kind::RoleOnly, Effect::Neutral),
        ];
        for (frame, want_kind, effect) in cases {
            let got = read_frame(200, frame);
            assert_eq!(kind(frame), want_kind);
            assert_eq!(got.effect, effect);
            assert_eq!(
                got.usage,
                Some(Usage {
                    prompt_tokens: 5,
                    completion_tokens: u64::from(effect == Effect::Commit),
                    total_tokens: 5 + u64::from(effect == Effect::Commit),
                })
            );
        }
    }

    #[test]
    fn every_frame_kind_has_its_fixed_effect() {
        // frame, kind
        let cases = [
            // content delta
            (b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".as_slice(), Kind::ContentDelta),
            // reasoning text, by either key
            (b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n".as_slice(), Kind::ContentDelta),
            (b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"thinking\"}}]}\n\n".as_slice(), Kind::ContentDelta),
            // a tool call and a fragment of its arguments
            (b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"f\",\"arguments\":\"\"}}]}}]}\n\n".as_slice(), Kind::ToolCallDelta),
            (b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\"}}]}}]}\n\n".as_slice(), Kind::ToolCallDelta),
            // role-only, with an empty string and with a finish reason
            (b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n".as_slice(), Kind::RoleOnly),
            (b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n".as_slice(), Kind::RoleOnly),
            (b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".as_slice(), Kind::RoleOnly),
            (b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null,\"reasoning_content\":null}}]}\n\n".as_slice(), Kind::RoleOnly),
            // keepalive
            (b": keepalive\n\n".as_slice(), Kind::Keepalive),
            // usage chunk
            (b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n".as_slice(), Kind::UsageChunk),
            // error frame, by an error object and by not parsing
            (b"data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\",\"code\":500}}\n\n".as_slice(), Kind::Error),
            (b"data: not json\n\n".as_slice(), Kind::Error),
            // end marker
            (b"data: [DONE]\n\n".as_slice(), Kind::End),
        ];
        for (frame, want) in cases {
            assert_eq!(kind(frame), want, "{frame:?}");
            assert_eq!(read_frame(200, frame).effect, want.effect(), "{frame:?}");
            assert_eq!(read_frame(200, frame), read_frame(200, frame), "pure");
        }
        let effects: Vec<(Kind, Effect)> = [
            Kind::ContentDelta,
            Kind::ToolCallDelta,
            Kind::RoleOnly,
            Kind::Keepalive,
            Kind::UsageChunk,
            Kind::Error,
            Kind::End,
        ]
        .into_iter()
        .map(|k| (k, k.effect()))
        .collect();
        assert_eq!(
            effects,
            vec![
                (Kind::ContentDelta, Effect::Commit),
                (Kind::ToolCallDelta, Effect::Commit),
                (Kind::RoleOnly, Effect::Neutral),
                (Kind::Keepalive, Effect::Neutral),
                (Kind::UsageChunk, Effect::Neutral),
                (Kind::Error, Effect::Fail),
                (Kind::End, Effect::End),
            ]
        );
    }

    #[test]
    fn a_role_only_frame_then_an_error_frame_fails_before_anything_committed() {
        let frames = split(STREAM, DEFAULT_MAX_FRAME_BYTES).unwrap();
        assert_eq!(read_frame(200, &frames[0]).effect, Effect::Neutral);
        let error =
            b"data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\",\"code\":500}}\n\n";
        assert_eq!(kind(error), Kind::Error);
        // A `200`, a role-only frame, then the error: nothing has committed
        // when the failure arrives, so the attempt fails over.
        let stream = [frames[0].as_slice(), error].concat();
        let effects: Vec<Effect> = split(&stream, 1024)
            .unwrap()
            .iter()
            .map(|f| read_frame(200, f).effect)
            .collect();
        assert_eq!(effects, vec![Effect::Neutral, Effect::Fail]);
        // The reasoning frame that follows the role-only one commits.
        assert_eq!(read_frame(200, &frames[1]).effect, Effect::Commit);
        // Reading is pure: after a commit the same frame reads the same,
        // and whether it passes through is the shell's decision.
        assert_eq!(read_frame(200, error), Reading::new(Effect::Fail));
    }

    #[test]
    fn the_status_table_decides_before_the_frame_is_read() {
        // frame that would commit, would end, and an error body
        let delta = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let done = b"data: [DONE]\n\n";
        let error = b"{\"error\":{\"message\":\"bad\"}}";
        // status, effect
        let cases = [
            (400u16, Effect::Answer),
            (413, Effect::Answer),
            (422, Effect::Answer),
            (302, Effect::Fail),
            (301, Effect::Fail),
            (401, Effect::Fail),
            (403, Effect::Fail),
            (404, Effect::Fail),
            (408, Effect::Fail),
            (429, Effect::Fail),
            (500, Effect::Fail),
            (502, Effect::Fail),
            (503, Effect::Fail),
        ];
        for (status, effect) in cases {
            for frame in [delta.as_slice(), done, error] {
                let reading = read_frame(status, frame);
                assert_eq!(reading.effect, effect, "{status} {frame:?}");
                assert!(reading.usage.is_none(), "{status}");
            }
            assert_eq!(read_body(status, error).effect, effect, "{status}");
        }
        for status in [200u16, 201, 204, 299] {
            assert_eq!(read_frame(status, delta).effect, Effect::Commit, "{status}");
            assert_eq!(read_frame(status, done).effect, Effect::End, "{status}");
        }
    }

    #[test]
    fn a_non_streamed_body_commits_and_reads_usage_only_when_reported() {
        // body, want usage
        let cases = [
            (
                br#"{"id":"c1","choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":163,"completion_tokens":47,"total_tokens":210,"prompt_tokens_details":{"cached_tokens":12},"completion_tokens_details":{"reasoning_tokens":21}}}"#.as_slice(),
                USAGE,
            ),
            (br#"{"id":"c1","choices":[]}"#.as_slice(), None),
            (br#"{"id":"c1","usage":null}"#.as_slice(), None),
            (br#"{"id":"c1","usage":{}}"#.as_slice(), None),
            (b"not json".as_slice(), None),
            (b"".as_slice(), None),
        ];
        for (body, want) in cases {
            let reading = read_body(200, body);
            assert_eq!(reading.effect, Effect::Commit, "{body:?}");
            assert_eq!(reading.usage, want, "{body:?}");
            // Nothing is synthesized: the estimate stays the only figure.
            assert!(reading.usage.is_none() || want.is_some());
        }
        // The counts are the backend's, not a sum switchman computed.
        let odd = read_body(
            200,
            br#"{"usage":{"prompt_tokens":10,"completion_tokens":0,"total_tokens":99}}"#,
        );
        assert_eq!(
            odd.usage,
            Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 0,
                total_tokens: 99
            })
        );
        // A chunk whose usage names one count reports that one alone.
        let partial = read_frame(
            200,
            b"data: {\"choices\":[],\"usage\":{\"total_tokens\":4}}\n\n",
        );
        assert_eq!(
            partial.usage,
            Some(Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 4
            })
        );
    }

    #[test]
    fn a_frame_after_done_is_still_read_by_its_bytes() {
        // Reading is pure: the frame's place in the stream is the shell's
        // to track. A usage chunk some backends send after `[DONE]` is
        // recorded, and a delta after it would still commit.
        let late_usage = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n";
        let late_delta = b"data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n";
        let stream = [b"data: [DONE]\n\n".as_slice(), late_usage, late_delta].concat();
        let frames = split(&stream, 1024).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(read_frame(200, &frames[0]).effect, Effect::End);
        assert_eq!(kind(late_usage), Kind::UsageChunk);
        assert_eq!(
            read_frame(200, &frames[1]).usage.map(|u| u.total_tokens),
            Some(3)
        );
        assert_eq!(read_frame(200, &frames[2]).effect, Effect::Commit);
    }

    #[test]
    fn a_frame_over_the_limit_fails_instead_of_growing() {
        let long = format!("data: {}\n\n", "PAYLOAD".repeat(8));
        // A frame under the limit reads; the same bytes over it fail with
        // the frame's index and size, and no byte of it.
        assert_eq!(split(long.as_bytes(), long.len()).unwrap().len(), 1);
        let err = split(long.as_bytes(), 16).unwrap_err();
        assert_eq!(
            err,
            FrameTooLarge {
                index: 0,
                size: 64,
                limit: 16
            }
        );
        assert_eq!(
            err.to_string(),
            "frame 0 reached 64 bytes, over the limit of 16"
        );
        assert!(!err.to_string().contains("PAYLOAD"), "no frame text");
        assert!(!format!("{err:?}").contains("PAYLOAD"), "no frame text");

        // Byte by byte, the failure comes as soon as the limit is crossed
        // and not before.
        let mut splitter = Splitter::new(16);
        let mut failed_at = None;
        for (index, byte) in long.bytes().enumerate() {
            if let Err(err) = splitter.push(&[byte]) {
                failed_at = Some((index, err));
                break;
            }
        }
        let (index, err) = failed_at.expect("the frame fails");
        assert_eq!(index, 16, "the 17th byte crosses the limit");
        assert_eq!(
            err,
            FrameTooLarge {
                index: 0,
                size: 17,
                limit: 16
            }
        );

        // The second frame is the one too long: the index says so.
        let short = "data: a\n\n";
        let stream = format!("{short}{long}{long}");
        let err = split(stream.as_bytes(), 16).unwrap_err();
        assert_eq!(
            err,
            FrameTooLarge {
                index: 1,
                size: 64,
                limit: 16
            }
        );

        // A frame still waiting for its end fails as soon as it grows past
        // the limit, naming the frame it is.
        let mut splitter = Splitter::new(16);
        assert_eq!(splitter.push(short.as_bytes()).unwrap().len(), 1);
        let err = splitter.push(&long.as_bytes()[..17]).unwrap_err();
        assert_eq!(
            err,
            FrameTooLarge {
                index: 1,
                size: 17,
                limit: 16
            }
        );
    }

    #[test]
    fn a_stream_that_ends_without_a_blank_line_keeps_its_tail() {
        // stream, want frames
        let cases: [(&[u8], Vec<&[u8]>); 4] = [
            (b"data: [DONE]", vec![b"data: [DONE]"]),
            (
                b"data: a\n\ndata: [DONE]",
                vec![b"data: a\n\n", b"data: [DONE]"],
            ),
            (b"data: a\n", vec![b"data: a\n"]),
            (b"data: a\r", vec![b"data: a\r"]),
        ];
        for (stream, want) in cases {
            let got = split(stream, 1024).unwrap();
            assert_eq!(got, want, "{stream:?}");
        }
        let mut splitter = Splitter::new(1024);
        assert_eq!(splitter.finish().unwrap(), None);
        assert_eq!(splitter.push(b"data: a\n\n").unwrap().len(), 1);
        assert_eq!(splitter.finish().unwrap(), None);
        // A `\r` on its own at the end of a chunk may start `\r\n`: it waits.
        let mut splitter = Splitter::new(1024);
        assert!(splitter.push(b"data: a\r").unwrap().is_empty());
        assert_eq!(
            splitter.push(b"\n\r\n").unwrap(),
            vec![b"data: a\r\n\r\n".to_vec()]
        );
        assert_eq!(splitter.finish().unwrap(), None);
    }

    #[test]
    fn multi_line_data_is_joined_and_other_fields_are_ignored() {
        let frame = b"event: message\nid: 7\ndata: {\"choices\":[{\"delta\":\ndata: {\"content\":\"hi\"}}]}\nretry: 100\n\n";
        assert_eq!(kind(frame), Kind::ContentDelta);
        let done = b"data: [DONE]\ndata: \n\n";
        assert_eq!(kind(done), Kind::End);
        let no_space = b"data:{\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        assert_eq!(kind(no_space), Kind::ContentDelta);
    }

    #[test]
    fn a_stream_may_begin_with_a_byte_order_mark() {
        // The SSE spec ignores the byte order mark at the start of the
        // stream: the first frame's data lines are found with or without
        // it, and the mark stays in the bytes the client receives.
        let bom: [u8; 3] = [0xEF, 0xBB, 0xBF];
        let marked = [bom.as_slice(), STREAM].concat();
        let (frames, readings) = read(&[marked.as_slice()]);
        assert_eq!(frames.len(), 6);
        assert_eq!(readings, expected());
        assert_eq!(&frames[0][..bom.len()], &bom);
        // The first frame keeps its kind with the mark on it: without the
        // strip its `data:` line would not match and it would read as a
        // keepalive instead.
        assert_eq!(kind(&frames[0]), Kind::RoleOnly);
        // A chunk edge inside the mark changes nothing.
        for cut in 1..bom.len() {
            let (split_frames, split_readings) = read(&[&marked[..cut], &marked[cut..]]);
            assert_eq!(split_frames, frames, "cut at {cut}");
            assert_eq!(split_readings, readings, "cut at {cut}");
        }
        // Without the mark the stream reads the same.
        let (plain_frames, plain_readings) = read(&[STREAM]);
        assert_eq!(readings, plain_readings);
        assert_eq!(frames[1..], plain_frames[1..]);
        // A first frame that is a content delta commits with the mark on
        // it: that is the effect the mark once cost.
        let delta = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let marked_delta = [bom.as_slice(), delta.as_slice()].concat();
        let delta_frames = split(&marked_delta, 1024).unwrap();
        assert_eq!(kind(&delta_frames[0]), Kind::ContentDelta);
        assert_eq!(read_frame(200, &delta_frames[0]).effect, Effect::Commit);
    }

    #[test]
    fn no_error_names_the_frame_text() {
        // A sentinel per failure the shell must tell apart: the size, and
        // the kind of a frame that failed.
        let err = FrameTooLarge {
            index: 3,
            size: 9,
            limit: 8,
        };
        assert_eq!(
            err.to_string(),
            "frame 3 reached 9 bytes, over the limit of 8"
        );
        for k in [
            Kind::Error,
            Kind::ContentDelta,
            Kind::ToolCallDelta,
            Kind::RoleOnly,
            Kind::Keepalive,
            Kind::UsageChunk,
            Kind::End,
        ] {
            assert_eq!(k.to_string(), k.as_str());
            assert!(!k.as_str().is_empty());
        }
        let secret = b"data: {\"error\":{\"message\":\"hunter2\"}}\n\n";
        assert_eq!(kind(secret).to_string(), "error");
        assert!(!format!("{:?}", read_frame(200, secret)).contains("hunter2"));
    }

    proptest! {
        /// Splitting loses, reorders or changes no byte, and no input
        /// panics: the frames in order, then the tail, are the input.
        #[test]
        fn the_splitter_never_loses_or_reorders_bytes(chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..24), 0..24)) {
            let input: Vec<u8> = chunks.iter().flatten().cloned().collect();
            let mut splitter = Splitter::new(usize::MAX);
            let mut frames = Vec::new();
            for chunk in &chunks {
                frames.extend(splitter.push(chunk).unwrap());
            }
            frames.extend(splitter.finish().unwrap());
            let mut joined = Vec::new();
            for frame in &frames {
                joined.extend_from_slice(frame);
            }
            prop_assert_eq!(joined, input);
            // A frame is empty only when the input had nothing but line ends.
            prop_assert!(frames.iter().all(|f| !f.is_empty()));
            // The tail is held back until its end arrives.
            prop_assert!(splitter.finish().unwrap().is_none());
        }

        /// A whole stream splits the same however it was chunked, cap aside.
        #[test]
        fn any_chunking_reads_like_one_chunk(chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..24), 0..24), cuts in prop::collection::vec(0usize..64, 0..16)) {
            let input: Vec<u8> = chunks.iter().flatten().cloned().collect();
            let mut cut_points: Vec<usize> = cuts.iter().map(|c| c % (input.len() + 1)).collect();
            cut_points.sort_unstable();
            cut_points.dedup();
            let parts = cut_at(&input, &cut_points);
            let mut splitter = Splitter::new(usize::MAX);
            let mut frames = Vec::new();
            for part in &parts {
                frames.extend(splitter.push(part).unwrap());
            }
            frames.extend(splitter.finish().unwrap());
            prop_assert_eq!(frames, split(&input, usize::MAX).unwrap());
        }

        /// With a cap, any error is the size sentinel, and it comes with
        /// the frame's index and never its bytes.
        #[test]
        fn the_cap_fails_cleanly(chunk in prop::collection::vec(any::<u8>(), 0..512), limit in 1usize..64) {
            let mut splitter = Splitter::new(limit);
            let mut index = 0;
            for byte in &chunk {
                match splitter.push(std::slice::from_ref(byte)) {
                    Ok(frames) => index += frames.len(),
                    Err(err) => {
                        prop_assert_eq!(err.index, index);
                        prop_assert_eq!(err.limit, limit);
                        prop_assert!(err.size > limit);
                        return Ok(());
                    }
                }
            }
            if let Err(err) = splitter.finish() {
                prop_assert_eq!(err.index, index);
                prop_assert!(err.size > limit);
            }
        }
    }
}
