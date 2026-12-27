//! OSC 7501 program status: agent CLIs (claude, codex, grok, omp, agy) report
//! their own state as `ESC ] 7501 ; key=value:…` records, and ask whether the
//! terminal reads them with the query `ESC ] 7501 ; ?`.
//!
//! vte 0.15's `osc_dispatch` handles a fixed set of OSC numbers and sends every
//! other one to `_ => unhandled(params)`, so no `Handler` method ever sees 7501.
//! [`Scanner`] therefore reads the raw byte stream beside the parser. It only
//! observes: vte still receives every byte, in order.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

use super::emulator::sanitize_title;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// The bytes after `ESC ]` that open a sequence. `ESC]75010;` and `ESC]750;`
/// fail on the fifth and fourth byte.
const PREFIX: &[u8; 5] = b"7501;";

/// Largest payload kept, in bytes; a longer sequence is dropped whole.
const PAYLOAD_MAX_BYTES: usize = 4096;

/// Upper bound on id-scoped `blocked` records held open at once. codex opens at
/// most two (startup trust and update); the bound caps what a child can make
/// the emulator hold.
const STANDIN_MAX: usize = 16;

/// The state an agent reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Idle,
    Working,
    Done,
    /// Waiting on the user; `None` when the agent sent no `kind` or one this
    /// build does not know.
    Blocked(Option<Kind>),
    Error,
}

/// What a blocked agent waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Permission,
    Question,
    Auth,
}

/// One agent-reported status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramStatus {
    pub state: State,
    /// The record's `title`, decoded like `msg`: the name agy gives the
    /// conversation. `None` also when the conversation has no title, so never
    /// fill it in from an earlier record.
    pub title: Option<String>,
    /// The record's `msg`, decoded and passed through `sanitize_title`; `None`
    /// when absent, undecodable, or empty after sanitizing.
    pub msg: Option<String>,
}

/// The byte that ended a sequence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Terminator {
    Bel,
    /// `ESC \`.
    St,
}

impl Terminator {
    /// The answer to a query that ended with `self`. The answer is the query's
    /// own bytes: claude accepts any 7501 reply whose data starts with `?`.
    pub(super) const fn answer(self) -> &'static str {
        match self {
            Self::Bel => "\x1b]7501;?\x07",
            Self::St => "\x1b]7501;?\x1b\\",
        }
    }
}

/// What a record does to the status.
#[derive(Debug, Eq, PartialEq)]
enum Change {
    Set(ProgramStatus),
    Clear,
}

/// One well-formed status record.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct Record {
    change: Change,
    /// The `id=` value: set on claude's and grok's child records and on codex's
    /// startup dialogs.
    id: Option<Vec<u8>>,
}

/// A complete, well-formed OSC 7501 sequence.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Sequence {
    Query(Terminator),
    Record(Record),
}

#[derive(Clone, Copy, Debug, Default)]
enum ScanState {
    #[default]
    Ground,
    /// After an ESC outside a payload.
    Escape,
    /// After `ESC ]` and this many bytes of [`PREFIX`].
    Prefix(usize),
    Payload,
    /// After an ESC inside a payload: `\` ends the sequence, anything else
    /// aborts it.
    PayloadEscape,
}

/// Incremental OSC 7501 recognizer. State carries across calls, so a sequence
/// split at any byte yields what the whole sequence yields.
///
/// C1 forms (0x9d, 0x9c) are not recognized: the stream is UTF-8, where those
/// bytes are continuation bytes.
#[derive(Default)]
pub(super) struct Scanner {
    state: ScanState,
    payload: Vec<u8>,
}

impl Scanner {
    /// Scan `bytes` up to the end of the next complete, well-formed sequence.
    /// Return the offset just past its final byte, and the sequence. Return
    /// `None` once `bytes` is exhausted; a partial sequence stays buffered for
    /// the next call. A malformed record is skipped without a return.
    pub(super) fn next(&mut self, bytes: &[u8]) -> Option<(usize, Sequence)> {
        let mut at = 0;
        while at < bytes.len() {
            if matches!(self.state, ScanState::Ground) {
                // Only an ESC can start a sequence.
                at += bytes[at..].iter().position(|&b| b == ESC)?;
            }
            let byte = bytes[at];
            at += 1;
            if let Some(terminator) = self.step(byte)
                && let Some(sequence) = parse(&self.payload, terminator)
            {
                return Some((at, sequence));
            }
        }
        None
    }

    /// Advance the state machine by one byte; return the terminator when the
    /// byte ends a sequence.
    fn step(&mut self, byte: u8) -> Option<Terminator> {
        self.state = match self.state {
            ScanState::Ground if byte == ESC => ScanState::Escape,
            ScanState::Ground => ScanState::Ground,
            ScanState::Escape => after_escape(byte),
            ScanState::Prefix(matched) if byte == PREFIX[matched] => {
                if matched + 1 == PREFIX.len() {
                    self.payload.clear();
                    ScanState::Payload
                } else {
                    ScanState::Prefix(matched + 1)
                }
            }
            ScanState::Prefix(_) if byte == ESC => ScanState::Escape,
            ScanState::Prefix(_) => ScanState::Ground,
            ScanState::Payload => match byte {
                BEL => {
                    self.state = ScanState::Ground;
                    return Some(Terminator::Bel);
                }
                ESC => ScanState::PayloadEscape,
                CAN | SUB => ScanState::Ground,
                // vte's OSC string state ignores the other C0 controls, so
                // they are not part of the payload the terminal sees.
                0x00..=0x1f => ScanState::Payload,
                // Over the cap the sequence is dropped. Ground waits for the
                // next ESC, which is where resynchronization happens.
                _ if self.payload.len() == PAYLOAD_MAX_BYTES => ScanState::Ground,
                _ => {
                    self.payload.push(byte);
                    ScanState::Payload
                }
            },
            ScanState::PayloadEscape if byte == b'\\' => {
                self.state = ScanState::Ground;
                return Some(Terminator::St);
            }
            // The ESC aborted the payload; it may also open the next sequence.
            ScanState::PayloadEscape => after_escape(byte),
        };
        None
    }
}

/// The state after an ESC is followed by `byte`.
const fn after_escape(byte: u8) -> ScanState {
    match byte {
        b']' => ScanState::Prefix(0),
        ESC => ScanState::Escape,
        _ => ScanState::Ground,
    }
}

/// Parse one payload. `?` is the query; anything else must be a record.
fn parse(payload: &[u8], terminator: Terminator) -> Option<Sequence> {
    if payload == b"?" {
        return Some(Sequence::Query(terminator));
    }
    parse_record(payload).map(Sequence::Record)
}

/// Parse `:`-separated `key=value` fields in any order. `app` is parsed past;
/// unknown keys and fields without `=` are ignored. Return `None` for a missing
/// or unknown `state`, or a repeated known key.
fn parse_record(payload: &[u8]) -> Option<Record> {
    let (mut state, mut kind, mut id, mut title, mut msg) = (None, None, None, None, None);
    for field in payload.split(|&b| b == b':') {
        let Some(eq) = field.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, value) = (&field[..eq], &field[eq + 1..]);
        let slot = match key {
            b"state" => &mut state,
            b"kind" => &mut kind,
            b"id" => &mut id,
            b"title" => &mut title,
            b"msg" => &mut msg,
            _ => continue,
        };
        // Two values for one key: refuse the record rather than pick one.
        if slot.replace(value).is_some() {
            return None;
        }
    }
    let state = match state? {
        b"clear" => {
            return Some(Record {
                change: Change::Clear,
                id: id.map(<[u8]>::to_vec),
            });
        }
        b"idle" => State::Idle,
        b"working" => State::Working,
        b"done" => State::Done,
        b"blocked" => State::Blocked(kind.and_then(parse_kind)),
        b"error" => State::Error,
        _ => return None,
    };
    Some(Record {
        change: Change::Set(ProgramStatus {
            state,
            title: title.and_then(decode_text),
            msg: msg.and_then(decode_text),
        }),
        id: id.map(<[u8]>::to_vec),
    })
}

fn parse_kind(kind: &[u8]) -> Option<Kind> {
    match kind {
        b"permission" => Some(Kind::Permission),
        b"question" => Some(Kind::Question),
        b"auth" => Some(Kind::Auth),
        _ => None,
    }
}

/// Decode a `title` or `msg` value, padded standard base64 holding UTF-8 text,
/// then sanitize it for display. A failure drops only that field, never the
/// record.
fn decode_text(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8(B64.decode(raw).ok()?).ok()?;
    // `sanitize_title` deletes controls before it collapses whitespace, so a
    // `\n` between two words would join them. A multi-line `msg` (a question
    // and its options) must read as words separated by spaces.
    let text = text.replace(|c: char| c.is_control() && c.is_whitespace(), " ");
    let clean = sanitize_title(&text);
    (!clean.is_empty()).then_some(clean)
}

/// OSC 52 selector of the marker [`InFlight::push`] emits. vte hands OSC 52 to
/// `Handler::clipboard_store` with the selector's first byte. `f` is no
/// clipboard selector (`c`, `p`, `s`), so the emulator's handler can claim it
/// without shadowing a real store.
pub(super) const MARKER_SELECTOR: u8 = b'f';

/// Upper bound on records awaiting their marker. Records wait only inside an
/// open `?2026` frame, which vte caps at 2 MiB; the bound caps what a child can
/// make the emulator hold.
const IN_FLIGHT_MAX: usize = 256;

/// Records scanned from the raw stream, each waiting for vte to reach its
/// position.
///
/// vte holds every byte of an open `?2026` frame and replays them when the
/// frame lands, so an RIS or alternate-screen switch in the frame takes effect
/// only then. A record applied on arrival would see the screen as it was before
/// the frame. Instead, each record is queued and a marker, `ESC ] 52 ; f ;
/// <token> BEL`, is fed to vte right after it. vte reaches the marker at
/// exactly the record's byte position, frame or not, and the handler applies the
/// record there. The marker carries only the token: vte keeps at most 1024
/// bytes of one OSC, less than a record may hold.
#[derive(Default)]
pub(super) struct InFlight {
    records: std::collections::VecDeque<(u64, Record)>,
    next_token: u64,
}

impl InFlight {
    /// Queue `record` and return the marker bytes to feed vte after it.
    pub(super) fn push(&mut self, record: Record) -> Vec<u8> {
        let token = self.next_token;
        self.next_token += 1;
        if self.records.len() == IN_FLIGHT_MAX {
            // The dropped record's marker later finds nothing and is ignored.
            self.records.pop_front();
        }
        self.records.push_back((token, record));
        format!("\x1b]52;{};{token}\x07", char::from(MARKER_SELECTOR)).into_bytes()
    }

    /// The record a marker with `payload` stands for. Markers reach the handler
    /// in push order, so a genuine marker always names the oldest queued
    /// record. Any other payload (a child's own `ESC]52;f;…`, or the marker of
    /// a record dropped at the cap) yields nothing and leaves the queue intact.
    pub(super) fn take(&mut self, payload: &[u8]) -> Option<Record> {
        let token: u64 = std::str::from_utf8(payload).ok()?.parse().ok()?;
        match self.records.front() {
            Some((t, _)) if *t == token => self.records.pop_front().map(|(_, r)| r),
            _ => None,
        }
    }
}

/// A status and the alternate-screen epoch it was set in; `None` when it was
/// set on the primary screen.
struct Stamped {
    status: ProgramStatus,
    alt_epoch: Option<u64>,
}

impl Stamped {
    /// A primary-screen status holds until cleared. An alternate-screen status
    /// holds only while that same alt session is on screen: a TUI that exits
    /// without `clear` must not leave its status behind.
    fn current_at(&self, now: Option<u64>) -> Option<&ProgramStatus> {
        (self.alt_epoch.is_none() || self.alt_epoch == now).then_some(&self.status)
    }
}

/// The current status and the `id=` rule's state.
///
/// codex's startup trust and update dialogs exist on the wire only as
/// id-scoped `blocked` records, sent before its first id-less record. So until
/// an id-less record arrives, an open id-scoped `blocked` stands in for the
/// main status. While a main status is current, id-scoped records are claude's
/// and grok's children, which duplicate or sit under it, and are ignored.
///
/// The suppression lasts exactly as long as the main status. An alt-screen
/// TUI that exits without `clear` (crashed, killed) leaves an expired main
/// behind; a codex started next in the same PTY must still get its startup
/// dialogs, so an expired main suppresses nothing.
#[derive(Default)]
pub(super) struct StatusSlot {
    /// The last id-less status, possibly expired: see [`Self::main_at`].
    main: Option<Stamped>,
    /// Open id-scoped `blocked` records, oldest first.
    standins: Vec<(Vec<u8>, Stamped)>,
    /// Whether we have ever applied an id-less `working` record. Keep this through
    /// [`Self::reset`] because the program still has a conversation after clearing its
    /// status. See [`Self::reported_working`].
    reported_working: bool,
}

impl StatusSlot {
    /// Apply one record. `alt_epoch` is the current alternate-screen epoch, or
    /// `None` on the primary screen.
    pub(super) fn apply(&mut self, record: Record, alt_epoch: Option<u64>) {
        match (record.id, record.change) {
            // An id-less `clear` also restarts the `id=` rule: a second agent
            // started later in the same PTY gets its startup dialogs too.
            (None, Change::Clear) => self.reset(),
            (None, Change::Set(status)) => {
                self.reported_working |= status.state == State::Working;
                self.main = Some(Stamped { status, alt_epoch });
                self.standins.clear();
            }
            (Some(_), _) if self.main_at(alt_epoch).is_some() => {}
            (Some(id), Change::Set(status)) if matches!(status.state, State::Blocked(_)) => {
                self.standins.retain(|(open, _)| *open != id);
                if self.standins.len() == STANDIN_MAX {
                    self.standins.remove(0);
                }
                self.standins.push((id, Stamped { status, alt_epoch }));
            }
            (Some(id), Change::Clear) => self.standins.retain(|(open, _)| *open != id),
            (Some(_), Change::Set(_)) => {}
        }
    }

    /// Forget every status and restart the `id=` rule. Keep `reported_working`.
    pub(super) fn reset(&mut self) {
        *self = Self {
            reported_working: self.reported_working,
            ..Self::default()
        };
    }

    /// Whether the program has reported a turn (`working`) since we created this slot.
    /// Latch the report on the PTY reader thread as we apply it so we can remember a
    /// turn even if we never resolved a preview during it.
    pub(super) fn reported_working(&self) -> bool {
        self.reported_working
    }

    /// The status in effect when the current alternate-screen epoch is `now`
    /// (`None` on the primary screen): the main status while it is current,
    /// else the most recent current stand-in.
    pub(super) fn current(&self, now: Option<u64>) -> Option<&ProgramStatus> {
        self.main_at(now).or_else(|| {
            self.standins
                .iter()
                .rev()
                .find_map(|(_, stamped)| stamped.current_at(now))
        })
    }

    /// The main status, if one was set and is current at `now`.
    fn main_at(&self, now: Option<u64>) -> Option<&ProgramStatus> {
        self.main.as_ref()?.current_at(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(text: &str) -> String {
        B64.encode(text)
    }

    /// Run `chunks` through one scanner and collect every sequence, checking
    /// that each reported end offset lands inside its chunk.
    fn scan(chunks: &[&[u8]]) -> Vec<Sequence> {
        let mut scanner = Scanner::default();
        let mut found = Vec::new();
        for chunk in chunks {
            let mut rest = *chunk;
            while let Some((end, sequence)) = scanner.next(rest) {
                assert!(end > 0 && end <= rest.len());
                found.push(sequence);
                rest = &rest[end..];
            }
        }
        found
    }

    fn set(state: State, msg: Option<&str>, id: Option<&str>) -> Sequence {
        set_titled(state, None, msg, id)
    }

    fn set_titled(
        state: State,
        title: Option<&str>,
        msg: Option<&str>,
        id: Option<&str>,
    ) -> Sequence {
        Sequence::Record(Record {
            change: Change::Set(ProgramStatus {
                state,
                title: title.map(str::to_owned),
                msg: msg.map(str::to_owned),
            }),
            id: id.map(|id| id.as_bytes().to_vec()),
        })
    }

    fn clear(id: Option<&str>) -> Sequence {
        Sequence::Record(Record {
            change: Change::Clear,
            id: id.map(|id| id.as_bytes().to_vec()),
        })
    }

    fn bel(payload: &str) -> Vec<u8> {
        format!("\x1b]7501;{payload}\x07").into_bytes()
    }

    fn st(payload: &str) -> Vec<u8> {
        format!("\x1b]7501;{payload}\x1b\\").into_bytes()
    }

    /// Parse exactly one sequence from `bytes`.
    fn one(bytes: &[u8]) -> Option<Sequence> {
        let mut found = scan(&[bytes]);
        assert!(found.len() <= 1, "{found:?}");
        found.pop()
    }

    /// The end offset is just past the final byte, for both terminators.
    #[test]
    fn end_offset_is_just_past_the_terminator() {
        let mut scanner = Scanner::default();
        let mut bytes = b"ab".to_vec();
        bytes.extend(bel("?"));
        let bel_end = bytes.len();
        bytes.extend(b"cd\x1b[c");
        bytes.extend(st("?"));
        let st_end = bytes.len();
        bytes.extend(b"tail");

        let (end, sequence) = scanner.next(&bytes).unwrap();
        assert_eq!((end, sequence), (bel_end, Sequence::Query(Terminator::Bel)));
        let (end, sequence) = scanner.next(&bytes[bel_end..]).unwrap();
        assert_eq!(
            (bel_end + end, sequence),
            (st_end, Sequence::Query(Terminator::St))
        );
        assert_eq!(scanner.next(&bytes[st_end..]), None);
    }

    /// A stream split at every byte offset, and fed one byte at a time, yields
    /// exactly what the whole stream yields.
    #[test]
    fn every_split_equals_the_whole() {
        let mut stream = b"text\x1b[1mbold".to_vec();
        stream.extend(bel("?"));
        stream.extend(bel(&format!(
            "state=working:app=claude-code:msg={}",
            b64("Running two sequential sleeps")
        )));
        stream.extend(b"\x1b]0;title\x07\x1b[c");
        stream.extend(st("?"));
        stream.extend(st("state=blocked:kind=question:app=omp"));
        stream.extend(st("state=clear"));
        let whole = scan(&[&stream]);
        assert_eq!(whole.len(), 5, "premise: {whole:?}");

        for cut in 0..=stream.len() {
            let (head, tail) = stream.split_at(cut);
            assert_eq!(scan(&[head, tail]), whole, "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(scan(&bytes), whole, "one byte per call");
    }

    /// BEL and ST both terminate, and the query remembers which one it got.
    #[test]
    fn bel_and_st_terminate() {
        assert_eq!(one(&bel("?")), Some(Sequence::Query(Terminator::Bel)));
        assert_eq!(one(&st("?")), Some(Sequence::Query(Terminator::St)));
        assert_eq!(one(&bel("state=idle")), Some(set(State::Idle, None, None)));
        assert_eq!(one(&st("state=idle")), Some(set(State::Idle, None, None)));
        assert_eq!(Terminator::Bel.answer(), "\x1b]7501;?\x07");
        assert_eq!(Terminator::St.answer(), "\x1b]7501;?\x1b\\");
    }

    /// CAN, SUB, and ESC followed by anything but `\` abort the sequence.
    #[test]
    fn can_sub_and_esc_other_abort() {
        assert_eq!(one(b"\x1b]7501;state=idle\x18\x07"), None);
        assert_eq!(one(b"\x1b]7501;state=idle\x1a\x07"), None);
        assert_eq!(one(b"\x1b]7501;state=idle\x1b[c\x07"), None);
        assert_eq!(one(b"\x1b]7501;state=idle\x1bx\x1b\\"), None);
        // An abort inside the prefix as well.
        assert_eq!(one(b"\x1b]75\x18\x30\x31;state=idle\x07"), None);
    }

    /// The ESC that aborts one sequence can open the next.
    #[test]
    fn aborting_esc_starts_a_new_sequence() {
        let mut stream = b"\x1b]7501;state=working".to_vec();
        stream.extend(bel("?"));
        assert_eq!(scan(&[&stream]), vec![Sequence::Query(Terminator::Bel)]);
        // Split right after the aborting ESC.
        assert_eq!(
            scan(&[b"\x1b]7501;state=working\x1b", b"]7501;state=idle\x1b\\"]),
            vec![set(State::Idle, None, None)]
        );
        // A doubled ESC: the second one opens the sequence.
        let mut stream = b"\x1b\x1b".to_vec();
        stream.extend(&bel("?")[1..]);
        assert_eq!(scan(&[&stream]), vec![Sequence::Query(Terminator::Bel)]);
    }

    /// A payload of exactly the cap is kept; one byte more drops the sequence,
    /// and the next sequence is read normally.
    #[test]
    fn payload_cap_drops_then_recovers() {
        let fill = |len: usize| {
            let head = "state=idle:pad=";
            format!("{head}{}", "x".repeat(len - head.len()))
        };
        assert_eq!(
            one(&bel(&fill(PAYLOAD_MAX_BYTES))),
            Some(set(State::Idle, None, None))
        );

        let mut stream = bel(&fill(PAYLOAD_MAX_BYTES + 1));
        stream.extend(st("state=done"));
        assert_eq!(scan(&[&stream]), vec![set(State::Done, None, None)]);
        // Recovery also holds when the next sequence starts at the aborting ESC
        // of the overlong one.
        let mut stream = format!("\x1b]7501;{}", fill(PAYLOAD_MAX_BYTES + 100)).into_bytes();
        stream.extend(bel("?"));
        assert_eq!(scan(&[&stream]), vec![Sequence::Query(Terminator::Bel)]);
    }

    /// Other OSC numbers, and near-miss numbers, are not 7501.
    #[test]
    fn other_oscs_are_ignored() {
        assert_eq!(one(b"\x1b]0;state=idle\x07"), None);
        assert_eq!(one(b"\x1b]52;c;aGk=\x07"), None);
        assert_eq!(one(b"\x1b]75010;state=idle\x07"), None);
        assert_eq!(one(b"\x1b]750;state=idle\x07"), None);
        assert_eq!(one(b"\x1b]7501state=idle\x07"), None);
        // C1 OSC (0x9d) is not recognized.
        assert_eq!(one(b"\x9d7501;state=idle\x07"), None);
    }

    /// C0 controls other than BEL, CAN, SUB and ESC are dropped from the
    /// payload, as vte's OSC string state drops them.
    #[test]
    fn stray_c0_controls_are_not_payload() {
        assert_eq!(
            one(b"\x1b]7501;state=id\r\nle\x07"),
            Some(set(State::Idle, None, None))
        );
    }

    /// Every record verbatim from the live probes.
    #[test]
    fn verbatim_probe_records() {
        let cases: [(Vec<u8>, Sequence); 18] = [
            (bel("?"), Sequence::Query(Terminator::Bel)),
            (
                bel("state=idle:app=claude-code"),
                set(State::Idle, None, None),
            ),
            (
                bel(&format!(
                    "state=working:app=claude-code:msg={}",
                    b64("Running two sequential sleeps")
                )),
                set(State::Working, Some("Running two sequential sleeps"), None),
            ),
            (
                bel(&format!(
                    "state=blocked:app=claude-code:kind=permission:msg={}",
                    b64("approve Bash: echo hi > /tmp/p7501-claude/a.txt")
                )),
                set(
                    State::Blocked(Some(Kind::Permission)),
                    Some("approve Bash: echo hi > /tmp/p7501-claude/a.txt"),
                    None,
                ),
            ),
            (
                bel(&format!(
                    "state=working:app=claude-code:id=a2609173522d49067:title={}",
                    b64("Run two sequential sleeps")
                )),
                set_titled(
                    State::Working,
                    Some("Run two sequential sleeps"),
                    None,
                    Some("a2609173522d49067"),
                ),
            ),
            (
                bel("state=clear:id=a2609173522d49067"),
                clear(Some("a2609173522d49067")),
            ),
            (
                bel(&format!(
                    "state=done:app=claude-code:msg={}",
                    b64("subagent finished two foreground sleep 19 runs")
                )),
                set(
                    State::Done,
                    Some("subagent finished two foreground sleep 19 runs"),
                    None,
                ),
            ),
            (
                bel(&format!(
                    "state=error:app=claude-code:msg={}",
                    b64(
                        "API Error: Connection refused \u{2014} a firewall or proxy may be blocking it (ECONNREFUSED)"
                    )
                )),
                set(
                    State::Error,
                    Some(
                        "API Error: Connection refused \u{2014} a firewall or proxy may be blocking it (ECONNREFUSED)",
                    ),
                    None,
                ),
            ),
            (bel("state=clear"), clear(None)),
            (
                st(&format!(
                    "state=blocked:kind=permission:app=omp:msg={}",
                    b64("Allow tool: bash Command: echo hi")
                )),
                set(
                    State::Blocked(Some(Kind::Permission)),
                    Some("Allow tool: bash Command: echo hi"),
                    None,
                ),
            ),
            (
                st(&format!(
                    "state=blocked:kind=question:app=omp:msg={}",
                    b64("Pick a color")
                )),
                set(
                    State::Blocked(Some(Kind::Question)),
                    Some("Pick a color"),
                    None,
                ),
            ),
            (
                st(&format!(
                    "state=error:app=omp:msg={}",
                    b64("401 Missing Authentication header")
                )),
                set(
                    State::Error,
                    Some("401 Missing Authentication header"),
                    None,
                ),
            ),
            (
                st("state=blocked:app=codex:kind=permission:id=startup/trust"),
                set(
                    State::Blocked(Some(Kind::Permission)),
                    None,
                    Some("startup/trust"),
                ),
            ),
            (
                st("state=clear:id=startup/trust"),
                clear(Some("startup/trust")),
            ),
            (
                st("state=blocked:app=codex:kind=question:id=startup/update"),
                set(
                    State::Blocked(Some(Kind::Question)),
                    None,
                    Some("startup/update"),
                ),
            ),
            (st("state=error:app=codex"), set(State::Error, None, None)),
            (
                st(&format!(
                    "state=done:id=s0:app=grok:title={}:msg={}",
                    b64("Session zero"),
                    b64("Turn complete in 2.3s.")
                )),
                set_titled(
                    State::Done,
                    Some("Session zero"),
                    Some("Turn complete in 2.3s."),
                    Some("s0"),
                ),
            ),
            (st("?"), Sequence::Query(Terminator::St)),
        ];
        for (bytes, expected) in cases {
            assert_eq!(
                one(&bytes),
                Some(expected),
                "{}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    /// agy's id-less records: `title` in every state, `msg` beside it only in
    /// `blocked`, `done` and `error`, and neither before the conversation has a
    /// title.
    #[test]
    fn agy_records_keep_title_and_msg_apart() {
        let kite = b64("Write a kite story");
        let cases: [(String, Sequence); 6] = [
            (
                "state=working:app=antigravity".to_string(),
                set(State::Working, None, None),
            ),
            (
                format!("state=working:app=antigravity:title={kite}"),
                set_titled(State::Working, Some("Write a kite story"), None, None),
            ),
            (
                format!("state=idle:app=antigravity:title={kite}"),
                set_titled(State::Idle, Some("Write a kite story"), None, None),
            ),
            (
                format!(
                    "state=done:app=antigravity:title={}:msg={}",
                    b64("Reply with word two"),
                    b64("two")
                ),
                set_titled(State::Done, Some("Reply with word two"), Some("two"), None),
            ),
            (
                format!(
                    "state=blocked:app=antigravity:kind=permission:title={kite}:msg={}",
                    b64("Approve Bash: echo hi > out.txt")
                ),
                set_titled(
                    State::Blocked(Some(Kind::Permission)),
                    Some("Write a kite story"),
                    Some("Approve Bash: echo hi > out.txt"),
                    None,
                ),
            ),
            (
                format!(
                    "state=error:app=antigravity:title={kite}:msg={}",
                    b64("quota exceeded")
                ),
                set_titled(
                    State::Error,
                    Some("Write a kite story"),
                    Some("quota exceeded"),
                    None,
                ),
            ),
        ];
        for (payload, expected) in cases {
            assert_eq!(one(&bel(&payload)).as_ref(), Some(&expected), "{payload}");
            assert_eq!(one(&st(&payload)), Some(expected), "{payload}");
        }
    }

    /// Field order does not matter.
    #[test]
    fn field_order_is_free() {
        let msg = b64("Pick a color");
        let title = b64("Paint the shed");
        let expected = set_titled(
            State::Blocked(Some(Kind::Question)),
            Some("Paint the shed"),
            Some("Pick a color"),
            Some("x"),
        );
        for payload in [
            format!("state=blocked:app=omp:kind=question:id=x:title={title}:msg={msg}"),
            format!("msg={msg}:title={title}:id=x:kind=question:app=omp:state=blocked"),
            format!("title={title}:kind=question:state=blocked:msg={msg}:app=omp:id=x"),
            format!("id=x:msg={msg}:state=blocked:title={title}:kind=question:app=omp"),
        ] {
            assert_eq!(one(&st(&payload)).as_ref(), Some(&expected), "{payload}");
        }
    }

    /// Unknown keys and bare fields are ignored; the record stands.
    #[test]
    fn unknown_keys_are_ignored() {
        assert_eq!(
            one(&st("state=working:mood=calm:flag:=x:app=")),
            Some(set(State::Working, None, None))
        );
    }

    /// A missing or unknown `state`, or a repeated known key, drops the record.
    #[test]
    fn unknown_state_drops_the_record() {
        assert_eq!(one(&st("state=sleeping:app=omp")), None);
        assert_eq!(one(&st("state=:app=omp")), None);
        assert_eq!(one(&st("app=omp:kind=permission")), None);
        assert_eq!(one(&st("state")), None);
        assert_eq!(one(&st("")), None);
        assert_eq!(one(&st("?x")), None);
        assert_eq!(one(&st("state=idle:state=working")), None);
        assert_eq!(one(&st("state=idle:msg=YQ==:msg=Yg==")), None);
        assert_eq!(one(&st("state=idle:title=YQ==:title=Yg==")), None);
        // Undecodable values repeat the key all the same.
        assert_eq!(one(&st("state=idle:title=:title=")), None);
    }

    /// An unknown or missing `kind` on `blocked` is "blocked, kind unknown";
    /// `kind` on any other state is ignored.
    #[test]
    fn unknown_kind_is_blocked_without_kind() {
        assert_eq!(
            one(&st("state=blocked:kind=telepathy")),
            Some(set(State::Blocked(None), None, None))
        );
        assert_eq!(
            one(&st("state=blocked")),
            Some(set(State::Blocked(None), None, None))
        );
        assert_eq!(
            one(&st("state=blocked:kind=auth")),
            Some(set(State::Blocked(Some(Kind::Auth)), None, None))
        );
        assert_eq!(
            one(&st("state=working:kind=permission")),
            Some(set(State::Working, None, None))
        );
    }

    /// A `msg` that fails base64, fails UTF-8, or sanitizes to nothing is
    /// dropped; the rest of the record is kept.
    #[test]
    fn bad_msg_drops_only_msg() {
        for msg in ["%%%", "YQ", "/w==", "", "ICAg"] {
            assert_eq!(
                one(&st(&format!("state=error:app=omp:msg={msg}"))),
                Some(set(State::Error, None, None)),
                "msg={msg}"
            );
        }
        // Non-UTF-8 bytes in the raw field.
        let mut bytes = b"\x1b]7501;state=done:msg=\xff\xfe:app=grok".to_vec();
        bytes.extend(b"\x1b\\");
        assert_eq!(one(&bytes), Some(set(State::Done, None, None)));
    }

    /// A `title` that fails base64, fails UTF-8, or sanitizes to nothing is
    /// dropped; the rest of the record, `msg` included, is kept.
    #[test]
    fn bad_title_drops_only_title() {
        let msg = b64("two");
        let controls_only = b64("\x07\x1b\u{202E}\n");
        for title in ["%%%", "YQ", "/w==", "", "ICAg", &controls_only] {
            assert_eq!(
                one(&st(&format!(
                    "state=done:app=antigravity:title={title}:msg={msg}"
                ))),
                Some(set(State::Done, Some("two"), None)),
                "title={title}"
            );
        }
        // Non-UTF-8 bytes in the raw field.
        let mut bytes = b"\x1b]7501;state=done:title=\xff\xfe:app=antigravity".to_vec();
        bytes.extend(b"\x1b\\");
        assert_eq!(one(&bytes), Some(set(State::Done, None, None)));
    }

    /// `msg` and `title` text goes through `sanitize_title`: controls and bidi
    /// overrides stripped, whitespace collapsed.
    #[test]
    fn text_is_sanitized() {
        let raw = b64("\u{202E}approve\x07 \x1b[31mrm\u{2066}  -rf\n");
        let clean = Some("approve [31mrm -rf");
        assert_eq!(
            one(&st(&format!("state=blocked:msg={raw}"))),
            Some(set(State::Blocked(None), clean, None))
        );
        assert_eq!(
            one(&st(&format!("state=blocked:title={raw}"))),
            Some(set_titled(State::Blocked(None), clean, None, None))
        );
    }

    /// A line break or tab between words reads as a space, not as nothing.
    #[test]
    fn text_line_breaks_separate_words() {
        let raw = b64("Pick\na color:\r\nRed\tBlue");
        let clean = Some("Pick a color: Red Blue");
        assert_eq!(
            one(&st(&format!("state=blocked:kind=question:msg={raw}"))),
            Some(set(State::Blocked(Some(Kind::Question)), clean, None))
        );
        assert_eq!(
            one(&st(&format!("state=idle:title={raw}"))),
            Some(set_titled(State::Idle, clean, None, None))
        );
    }

    fn record(payload: &str) -> Record {
        match one(&st(payload)) {
            Some(Sequence::Record(record)) => record,
            other => panic!("{payload}: {other:?}"),
        }
    }

    /// A title lasts as long as its own record: the next id-less record without
    /// `title=` leaves none, whatever its state, and neither does one whose
    /// title is undecodable.
    #[test]
    fn a_title_is_not_carried_to_the_next_record() {
        let titled = format!("state=working:title={}", b64("Write a kite story"));
        for next in [
            "state=idle",
            "state=working",
            "state=done:msg=dHdv",
            "state=blocked:kind=permission",
            "state=error",
            "state=working:title=%%%",
        ] {
            let mut slot = StatusSlot::default();
            slot.apply(record(&titled), None);
            assert_eq!(
                slot.current(None).and_then(|s| s.title.as_deref()),
                Some("Write a kite story")
            );
            slot.apply(record(next), None);
            assert_eq!(slot.current(None).map(|s| &s.title), Some(&None), "{next}");
        }
    }

    /// Stand-ins: the most recent open one wins, `clear:id` closes only its
    /// own, and a re-sent id moves to the front.
    #[test]
    fn most_recent_open_standin_wins() {
        let mut slot = StatusSlot::default();
        slot.apply(record("state=blocked:kind=permission:id=a"), None);
        slot.apply(record("state=blocked:kind=question:id=b"), None);
        assert_eq!(
            slot.current(None).map(|s| s.state),
            Some(State::Blocked(Some(Kind::Question)))
        );
        slot.apply(record("state=blocked:kind=auth:id=a"), None);
        assert_eq!(
            slot.current(None).map(|s| s.state),
            Some(State::Blocked(Some(Kind::Auth)))
        );
        slot.apply(record("state=clear:id=a"), None);
        assert_eq!(
            slot.current(None).map(|s| s.state),
            Some(State::Blocked(Some(Kind::Question)))
        );
        slot.apply(record("state=clear:id=b"), None);
        assert_eq!(slot.current(None), None);
    }

    /// The stand-in list is bounded: the oldest is evicted first.
    #[test]
    fn standins_are_bounded() {
        let mut slot = StatusSlot::default();
        for i in 0..STANDIN_MAX + 5 {
            slot.apply(record(&format!("state=blocked:id={i}")), None);
        }
        assert_eq!(slot.standins.len(), STANDIN_MAX);
        assert_eq!(slot.standins[0].0, b"5");
    }
}
