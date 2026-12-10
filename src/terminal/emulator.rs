//! `fleetcom` reconstructs each task's terminal state from raw PTY output.
//! `alacritty_terminal` provides the parser, visible grid, and scrollback.

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::Line,
    term::{
        Config, TermMode,
        cell::{Cell, Flags},
        test::TermSize,
    },
    vte::ansi::{self as vt, Handler, Processor},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

use super::program_status::{
    InFlight, MARKER_SELECTOR, ProgramStatus, Scanner, Sequence, StatusSlot,
};
use crate::{
    format::prefix_bytes,
    preview::ScreenFacts,
    protocol::{ClipboardKind, ScrollAction},
};

/// Mouse event classes requested by the child through DECSET 1000/1002/1003.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseProtocolMode {
    None,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// Coordinate encoding for mouse reports (DECSET 1005/1006).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseProtocolEncoding {
    Default,
    Utf8,
    Sgr,
}

/// Maximum decoded size of one buffered OSC 52 clipboard payload.
pub const CLIPBOARD_STORE_MAX_BYTES: usize = 1024 * 1024;

// A maximum-size store leaves the daemon base64-encoded in one `Event::ClipboardCopy` frame.
const _: () = assert!(
    crate::frame::fits_base64(CLIPBOARD_STORE_MAX_BYTES),
    "CLIPBOARD_STORE_MAX_BYTES must base64-encode to under frame::MAX_FRAME"
);

/// OSC 52 clipboard stores captured since the last drain.
#[derive(Debug, Default)]
pub struct ClipboardStores {
    /// Buffered stores, at most one per supported selector, ordered by arrival.
    pub stores: Vec<(ClipboardKind, String)>,
    /// Byte length of the most recent oversized store.
    pub oversized_len: Option<usize>,
}

/// Buffers backend-generated PTY responses while the parser advances. Other
/// events are discarded; [`ObservedTerm`] captures titles and clipboard stores.
struct ProbeSink {
    responses: Arc<Mutex<Vec<String>>>,
}

impl EventListener for ProbeSink {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let mut buf = self
                .responses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            buf.push(text);
        }
    }
}

/// Default-deny allowlist for backend-generated probe responses. `fleetcom`
/// forwards only CPR (`ESC[<row>;<col>R`), DSR-5 (`ESC[0n`), and primary DA
/// (`ESC[?<params>c`) responses.
fn allowed_probe_response(resp: &str) -> bool {
    let Some(body) = resp.strip_prefix("\x1b[") else {
        return false;
    };
    // DSR 5: the fixed "terminal ok" status reply.
    if body == "0n" {
        return true;
    }
    // CPR: exactly two numeric fields.
    if let Some(params) = body.strip_suffix('R') {
        let mut fields = params.split(';');
        return matches!(
            (fields.next(), fields.next(), fields.next()),
            (Some(row), Some(col), None) if is_digits(row) && is_digits(col)
        );
    }
    // Primary DA: `?`-prefixed attributes. Secondary DA uses `>` and fails
    // the prefix check.
    if let Some(params) = body.strip_prefix('?').and_then(|b| b.strip_suffix('c')) {
        return !params.is_empty() && params.bytes().all(|b| b.is_ascii_digit() || b == b';');
    }
    false
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Sanitized-title cap in UTF-8 bytes. Truncate at a character boundary, so the result
/// can undershoot by up to three bytes.
const TITLE_MAX_BYTES: usize = 512;

/// The bidi formatting controls stripped from titles: ALM, LRM/RLM, the
/// LRE/RLE/PDF/LRO/RLO embedding block, and the LRI/RLI/FSI/PDI isolate
/// block. A fixed set instead of a general-category `Cf` strip: `Cf` needs a
/// Unicode table and would also delete ZWJ (U+200D), mangling joined emoji.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitize child-controlled title text: strip C0/C1 controls and bidi
/// formatting controls, collapse each whitespace run to one space, trim the
/// ends, cap at [`TITLE_MAX_BYTES`] on a char boundary. Empty output means
/// the caller must unset its capture: a blank label is never displayed.
pub(super) fn sanitize_title(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        // `is_control` is category Cc: C0, DEL, and C1.
        if c.is_control() || is_bidi_control(c) {
            continue;
        }
        if c.is_whitespace() {
            // Collapsing also trims the start: a leading run sees empty
            // output and pushes nothing.
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    let cut = prefix_bytes(&out, TITLE_MAX_BYTES).len();
    out.truncate(cut);
    // Runs are already collapsed, so at most one trailing space survives
    // (possibly exposed by the truncation).
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// A sanitized title associated with one alternate-screen epoch. Each alternate-screen
/// entry starts a new epoch.
struct CapturedTitle {
    text: String,
    alt_epoch: u64,
}

/// Maximum number of zero-width characters retained per cell. This bounds
/// the otherwise unbounded vector created by repeated zero-width input.
const MAX_ZEROWIDTH: usize = 16;

/// Child-output byte threshold for scanning oversized zero-width vectors.
/// Counting bytes lets repeated marks trigger a scan without a separate timer.
const SWEEP_INTERVAL_BYTES: usize = 256 * 1024;

/// One task's parser, terminal grid, and buffered probe responses, plus the
/// facts observed while parsing: OSC 52 stores, OSC 7501 program status,
/// alternate-screen and title transitions, a grid revision counter, and the
/// zero-width sweep budget. The parser and grid advance together under the
/// same caller-held lock.
pub struct Emulator {
    term: Term<ProbeSink>,
    parser: Processor,
    responses: Arc<Mutex<Vec<String>>>,
    /// OSC 52 stores captured since the last drain.
    clipboard: ClipboardStores,
    /// Have [`ObservedTerm`] update title state for each parser event.
    alt_title: AltTitleState,
    /// Finds OSC 7501 sequences in the raw stream; vte never surfaces them.
    status_scanner: Scanner,
    /// The current OSC 7501 status.
    program_status: StatusSlot,
    /// OSC 7501 records scanned but not yet reached by vte.
    in_flight: InFlight,
    /// Bumped once per grid advance; cheap change detection for consumers
    /// that poll the grid.
    revision: u64,
    /// Bytes ingested since the last zero-width scan.
    bytes_since_sweep: usize,
}

impl Emulator {
    /// Drain buffered `PtyWrite` responses through the allowlist, preserving
    /// generation order. Runs after `advance`/`stop_sync` returns, outside
    /// the listener callback.
    fn drain_allowed(&self) -> Vec<String> {
        let mut buf = self
            .responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buf.drain(..)
            .filter(|r| allowed_probe_response(r))
            .collect()
    }

    /// Drain captured OSC 52 stores and the latest oversized-store length.
    pub fn drain_clipboard(&mut self) -> ClipboardStores {
        std::mem::take(&mut self.clipboard)
    }

    /// Whether the program has ever reported OSC 7501 `working` on this emulator,
    /// whatever its status now, including after `clear` or RIS. The latch is set where
    /// records apply, at their byte position on the PTY reader thread, because a turn
    /// can run while no client is connected, and `tick`, which resolves previews, runs
    /// only for a connected client. A preview-derived latch would miss such a turn.
    pub fn reported_working(&self) -> bool {
        self.program_status.reported_working()
    }

    /// Truncate zero-width characters in each active-grid cell to
    /// `MAX_ZEROWIDTH`. The scan covers the viewport and all scrollback rows.
    ///
    /// The inactive screen does not receive parsed output and is scanned only
    /// after it becomes active. Synchronized-update bytes are counted before
    /// they reach the grid, so cells applied after an early scan remain until
    /// a later scan.
    fn sweep_zerowidth(&mut self) {
        let grid = self.term.grid_mut();
        // History rows are negative Line indices, oldest first.
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32 - 1;
        for line in top..=bottom {
            for cell in &mut grid[Line(line)][..] {
                if cell.zerowidth().is_none_or(|z| z.len() <= MAX_ZEROWIDTH) {
                    continue;
                }
                // Rebuild the cell because `Cell` has no setter for
                // truncating its zero-width vector.
                let mut rebuilt = Cell {
                    c: cell.c,
                    fg: cell.fg,
                    bg: cell.bg,
                    flags: cell.flags,
                    extra: None,
                };
                if let Some(z) = cell.zerowidth() {
                    for &mark in &z[..MAX_ZEROWIDTH] {
                        rebuilt.push_zerowidth(mark);
                    }
                }
                rebuilt.set_underline_color(cell.underline_color());
                rebuilt.set_hyperlink(cell.hyperlink());
                *cell = rebuilt;
            }
        }
    }

    /// A fresh `rows`×`cols` grid retaining `scrollback` rows of history.
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        let responses = Arc::new(Mutex::new(Vec::new()));
        let config = Config {
            // Use fleetcom's per-task history limit instead of the backend
            // default.
            scrolling_history: scrollback,
            ..Config::default()
        };
        let term = Term::new(
            config,
            &TermSize::new(cols as usize, rows as usize),
            ProbeSink {
                responses: Arc::clone(&responses),
            },
        );
        Self {
            term,
            parser: Processor::new(),
            responses,
            clipboard: ClipboardStores::default(),
            alt_title: AltTitleState::default(),
            status_scanner: Scanner::default(),
            program_status: StatusSlot::default(),
            in_flight: InFlight::default(),
            revision: 0,
            bytes_since_sweep: 0,
        }
    }

    /// Parse raw child output into the grid and apply the OSC 7501 records it
    /// carries. Returns the replies for the child, in generation order: the
    /// backend's probe replies that pass the allowlist, and an answer to each
    /// OSC 7501 query. The caller owns delivering them.
    pub fn process(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut replies = Vec::new();
        let mut rest = bytes;
        // Split the chunk at the end of each 7501 sequence. claude emits 7501
        // only if the answer to its query reaches it before the reply to the
        // DA1 it sends right after, often in the same write. Advancing vte up
        // to the query's end and draining first puts the answer at the query's
        // byte position among the backend's replies; inside an open `?2026`
        // frame the answer still leaves on arrival, ahead of the DA1 reply vte
        // generates when the frame lands.
        //
        // A record is not applied here: an open frame holds the RIS and
        // alternate-screen switches before it until the frame lands. Its marker
        // goes to vte right after it instead, and the handler applies the record
        // when vte reaches that position (see `InFlight`).
        while let Some((end, sequence)) = self.status_scanner.next(rest) {
            replies.extend(self.advance(&rest[..end]));
            match sequence {
                Sequence::Query(terminator) => replies.push(terminator.answer().to_owned()),
                Sequence::Record(record) => {
                    let marker = self.in_flight.push(record);
                    replies.extend(self.advance(&marker));
                }
            }
            rest = &rest[end..];
        }
        replies.extend(self.advance(rest));
        self.revision += 1;
        self.bytes_since_sweep = self.bytes_since_sweep.saturating_add(bytes.len());
        if self.bytes_since_sweep >= SWEEP_INTERVAL_BYTES {
            self.bytes_since_sweep = 0;
            self.sweep_zerowidth();
        }
        replies
    }

    /// Feed `bytes` to the parser and drain the allowed replies they generated.
    fn advance(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut observed = ObservedTerm {
            term: &mut self.term,
            alt_title: &mut self.alt_title,
            clipboard: &mut self.clipboard,
            program_status: &mut self.program_status,
            in_flight: &mut self.in_flight,
        };
        self.parser.advance(&mut observed, bytes);
        self.drain_allowed()
    }

    /// The alt session on screen: the current alt-screen epoch, or `None` on
    /// the primary screen. A status is current only against the stamp it was
    /// set with.
    fn alt_stamp(&self) -> Option<u64> {
        self.alternate_screen().then_some(self.alt_title.epoch)
    }

    /// Stop synchronized buffering, record the advance, and drain allowed replies.
    fn land_sync_frame(&mut self) -> Vec<String> {
        let mut observed = ObservedTerm {
            term: &mut self.term,
            alt_title: &mut self.alt_title,
            clipboard: &mut self.clipboard,
            program_status: &mut self.program_status,
            in_flight: &mut self.in_flight,
        };
        self.parser.stop_sync(&mut observed);
        self.revision += 1;
        self.drain_allowed()
    }

    /// Terminate a `?2026` synchronized update whose timeout has expired,
    /// flushing the buffered frame into the grid; returns any allowlisted
    /// probe replies the flushed bytes generated. vte re-checks its timeout
    /// only when more bytes arrive, so a child that opens BSU and stalls
    /// would freeze its view until then. The core's periodic tick calls this
    /// to bound the stall. No-op while the timeout is still pending (an
    /// in-flight frame is not torn) and when no sync is open.
    pub fn flush_expired_sync(&mut self) -> Vec<String> {
        let expired = self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| deadline <= Instant::now());
        if !expired {
            return Vec::new();
        }
        self.land_sync_frame()
    }

    /// Apply an open `?2026` synchronized update to the grid without waiting for
    /// its timeout. Return any allowlisted probe replies the buffered bytes
    /// generate. At reader EOF, every child fd is closed and no closing ESU can
    /// arrive, so waiting for `flush_expired_sync` cannot protect an in-flight
    /// frame. Do nothing when no synchronized update is open.
    pub fn finish_output(&mut self) -> Vec<String> {
        if self.parser.sync_timeout().sync_timeout().is_none() {
            return Vec::new();
        }
        self.land_sync_frame()
    }

    /// The visible screen as ANSI bytes, plus cursor position and whether the
    /// child hid the cursor.
    pub fn formatted(&self) -> (Vec<u8>, (u16, u16), bool) {
        crate::ansi::formatted(&self.term)
    }

    /// Plain-text contents of the visible screen, one line per row.
    pub fn contents(&self) -> String {
        crate::ansi::contents(&self.term)
    }

    /// Which mouse events the child asked for; use the most recent DECSET (modes are
    /// kept mutually exclusive by the backend). DECSET 9 (X10) is not modeled, so an
    /// X10-only child gets no mouse reports.
    pub fn mouse_protocol_mode(&self) -> MouseProtocolMode {
        let mode = self.term.mode();
        if mode.contains(TermMode::MOUSE_MOTION) {
            MouseProtocolMode::AnyMotion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseProtocolMode::ButtonMotion
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseProtocolMode::PressRelease
        } else {
            MouseProtocolMode::None
        }
    }

    /// How mouse coordinates are encoded on the wire. Prefer SGR over UTF-8 if both
    /// bits are set. Normally, the other bit is cleared on each DECSET.
    pub fn mouse_protocol_encoding(&self) -> MouseProtocolEncoding {
        let mode = self.term.mode();
        if mode.contains(TermMode::SGR_MOUSE) {
            MouseProtocolEncoding::Sgr
        } else if mode.contains(TermMode::UTF8_MOUSE) {
            MouseProtocolEncoding::Utf8
        } else {
            MouseProtocolEncoding::Default
        }
    }

    /// Whether the child is on the alternate screen (DECSET 1049).
    pub fn alternate_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Whether wheel events should reach the child as arrow keys: requires
    /// the alternate screen and DECSET 1007, which defaults enabled.
    pub fn alternate_scroll(&self) -> bool {
        self.term
            .mode()
            .contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
    }

    /// Whether application cursor keys are on (DECSET 1).
    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// Whether the child opted into bracketed paste (DECSET 2004).
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Rows the viewport is scrolled back from live output.
    pub fn scrollback(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Move the viewport by `action`. The backend clamps every variant to
    /// retained history: a delta lands in `0..=history_size`, `Top` is the
    /// oldest stored row, `Live` is the live screen (offset 0).
    pub fn scroll(&mut self, action: ScrollAction) {
        self.term.scroll_display(match action {
            ScrollAction::Up(n) => Scroll::Delta(i32::from(n)),
            ScrollAction::Down(n) => Scroll::Delta(-i32::from(n)),
            ScrollAction::Top => Scroll::Top,
            ScrollAction::Live => Scroll::Bottom,
        });
    }

    /// Resize the grid to `rows`×`cols`.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        // Re-snapshot an unchanged restored floor after reflow. A floor that
        // already differs records primary output after the alt-screen exit.
        let untouched = self
            .alt_title
            .leave_floor
            .as_deref()
            .is_some_and(|snapshot| live_floor_of(&self.term) == snapshot);
        self.term
            .resize(TermSize::new(cols as usize, rows as usize));
        if untouched {
            self.alt_title.leave_floor = Some(live_floor_of(&self.term));
        }
        // Reflow changes grid contents without parser input, so cached screen
        // facts must be invalidated.
        self.revision += 1;
    }

    /// Grid size as `(rows, cols)`.
    #[cfg(test)]
    pub fn size(&self) -> (u16, u16) {
        (
            self.term.grid().screen_lines() as u16,
            self.term.grid().columns() as u16,
        )
    }

    /// Count of alt-screen entries observed so far. Production consults the
    /// epoch only inside this module (title stamping and `title`'s currency
    /// filter); the accessor exists for tests.
    #[cfg(test)]
    pub fn alt_epoch(&self) -> u64 {
        self.alt_title.epoch
    }
}

impl ScreenFacts for Emulator {
    /// Read the revision counter. `process`, sync-frame landings, and `resize`
    /// each increment it.
    fn revision(&self) -> u64 {
        self.revision
    }

    fn alternate_screen(&self) -> bool {
        Self::alternate_screen(self)
    }

    /// On the alternate screen, return a captured title only while its epoch is
    /// current. Return `None` for titles from earlier alt sessions. On the
    /// primary screen, return a staged title until the parser handles printable
    /// output; otherwise return the current captured title.
    fn title(&self) -> Option<&str> {
        // Surface a staged primary-screen title until printable output is parsed or the
        // alternate screen is entered.
        if !self.alternate_screen()
            && let Some(staged) = self.alt_title.staged_title.as_deref()
        {
            return Some(staged);
        }
        self.alt_title
            .title
            .as_ref()
            .filter(|t| t.alt_epoch == self.alt_title.epoch)
            .map(|t| t.text.as_str())
    }

    fn primary_title(&self) -> Option<&str> {
        self.alt_title.primary_title.as_deref()
    }

    /// The last non-blank row of the live screen, trailing padding trimmed;
    /// empty when the screen is blank. Ignores the scrollback view offset:
    /// `contents` follows `display_offset`, which would make a scrolled-back
    /// task preview historical rows instead of live output.
    fn live_floor(&self) -> String {
        live_floor_of(&self.term)
    }

    /// Return each live-viewport row from top to bottom with trailing padding
    /// removed. Ignore the scrollback offset so summary adapters scan live output.
    fn live_rows(&self) -> Vec<String> {
        (0..self.term.grid().screen_lines() as i32)
            .map(|row| live_row_text_of(&self.term, row))
            .collect()
    }

    fn alt_leave_floor(&self) -> Option<&str> {
        self.alt_title.leave_floor.as_deref()
    }

    /// Return the status only while it is current: not cleared, not reset
    /// by RIS, and, when set on the alternate screen, still within that alt
    /// session.
    fn program_status(&self) -> Option<&ProgramStatus> {
        self.program_status.current(self.alt_stamp())
    }
}

/// The last non-blank live row, with trailing padding removed. This free
/// function can run while `Term` is borrowed through a parser handler.
fn live_floor_of(term: &Term<ProbeSink>) -> String {
    for row in (0..term.grid().screen_lines() as i32).rev() {
        let text = live_row_text_of(term, row);
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

/// Plain text of one live-viewport row: wide-character spacers omitted, tabs
/// mapped to spaces, combining marks preserved, trailing padding trimmed.
/// Index rows `0..screen_lines` for live output regardless of the display
/// offset; apply the offset only when iterating for display.
///
/// Unlike [`crate::ansi::contents`], preserve glyphs in concealed (SGR 8) cells
/// and orphaned wide halves, and omit `LEADING_WIDE_CHAR_SPACER` cells (the
/// end-of-row spacer left when a wide glyph spills to the next row) instead
/// of emitting their blank: match harness output against stored grid text,
/// not replay-equivalent display text.
fn live_row_text_of(term: &Term<ProbeSink>, row: i32) -> String {
    let mut text = String::new();
    for cell in &term.grid()[Line(row)] {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        text.push(if cell.c == '\t' { ' ' } else { cell.c });
        if let Some(zerowidth) = cell.zerowidth() {
            text.extend(zerowidth.iter());
        }
    }
    text.truncate(text.trim_end_matches(' ').len());
    text
}

/// Update title state at parser-event boundaries. Retain and stage each nonempty
/// sanitized primary-screen title. On alternate-screen entry, promote the staged
/// title unless the parser has already cleared it after printable output.
#[derive(Default)]
struct AltTitleState {
    /// Count of alt-screen entries. Compared against
    /// `CapturedTitle::alt_epoch` to expire titles at app boundaries.
    epoch: u64,
    /// The live floor captured at each alt-screen exit, at the mode event
    /// itself: successor bytes in the same read have not parsed yet, so
    /// this is exactly what the restore left visible. Preview finalization
    /// compares the final floor against it to distinguish restored primary
    /// content from content written after teardown.
    leave_floor: Option<String>,
    /// Sanitized title owned by an alt session, epoch-stamped at its event.
    title: Option<CapturedTitle>,
    /// Sanitized title announced on the primary screen and awaiting the next
    /// alternate-screen entry. Discard on printable output or reset.
    staged_title: Option<String>,
    /// Last sanitized primary-screen title. Unlike `staged_title`, retain across
    /// printable output and alternate-screen entry. Clear on empty title or reset.
    primary_title: Option<String>,
    /// Mirror of the backend's raw (unsanitized) current title, kept only
    /// so the title-stack shadow pushes what the backend pushes.
    raw_title: Option<String>,
    /// Shadow of the backend title stack, needed because a backend pop does
    /// not emit a handler title event.
    title_stack: Vec<Option<String>>,
}

/// Match the backend title-stack capacity in [`AltTitleState::title_stack`].
const TITLE_STACK_SHADOW_MAX: usize = 4096;

/// Delegating [`Handler`] that forwards every parser event to the wrapped
/// [`Term`] and observes alt-screen transitions the moment they happen.
///
/// # Forwarding invariant
///
/// Delegate every `Handler` method to `Term` to avoid the default no-op.
/// Check delegation in `golden::wrapper_*`: replay each raw fixture through
/// the wrapper and raw backend, then compare styled bytes, text, cursor, and
/// alternate-screen state. Capture `clipboard_store` in this wrapper instead
/// of delegating it.
///
/// OSC 7501 never reaches a `Handler` method; `Emulator::process` scans for it
/// beside the parser and feeds vte an OSC 52 marker after each record. The
/// marker arrives in `clipboard_store`, which applies the record at its byte
/// position, inside a replayed `?2026` frame too. RIS resets the program
/// status here as well.
///
/// # Synchronized updates
///
/// Synchronized-update frames are buffered by the parser and applied through the
/// handler only in `advance` or `stop_sync`, both routed through this wrapper. Observe
/// transitions as they are applied to the grid; a byte scan could detect transitions
/// before buffered updates are applied.
struct ObservedTerm<'a> {
    term: &'a mut Term<ProbeSink>,
    alt_title: &'a mut AltTitleState,
    clipboard: &'a mut ClipboardStores,
    program_status: &'a mut StatusSlot,
    in_flight: &'a mut InFlight,
}

impl ObservedTerm<'_> {
    /// Update alternate-screen state after a delegated mode change. `was` is
    /// the backend's alt bit read before the delegation: transition detection
    /// needs the previous value, and the mode register only holds the
    /// current one.
    fn observe_alt(&mut self, was: bool) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if alt && !was {
            self.alt_title.epoch += 1;
            // Promote a staged primary-screen announce into the new epoch: consume the
            // staged copy so it cannot be reused for another entry.
            if let Some(text) = self.alt_title.staged_title.take() {
                self.alt_title.title = Some(CapturedTitle {
                    text,
                    alt_epoch: self.alt_title.epoch,
                });
            }
        }
        if !alt && was {
            self.alt_title.leave_floor = Some(live_floor_of(self.term));
        }
    }

    /// Assign a sanitized title to the current alternate-screen epoch, or stage and
    /// retain it when on the primary screen. Clear captured, staged, and retained
    /// titles on an empty title. Discard a staged title on printable output, but retain
    /// it across control traffic.
    fn observe_title(&mut self, title: Option<String>) {
        self.alt_title.raw_title.clone_from(&title);
        let text = title
            .map(|raw| sanitize_title(&raw))
            .filter(|text| !text.is_empty());
        let Some(text) = text else {
            self.alt_title.title = None;
            self.alt_title.staged_title = None;
            self.alt_title.primary_title = None;
            return;
        };
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.alt_title.title = Some(CapturedTitle {
                text,
                alt_epoch: self.alt_title.epoch,
            });
        } else {
            self.alt_title.staged_title = Some(text.clone());
            self.alt_title.primary_title = Some(text);
        }
    }
}

/// Generate [`Handler`] methods that forward each call to the wrapped terminal.
macro_rules! delegate {
    ($($name:ident($($arg:ident: $ty:ty),*);)+) => {
        $(
            fn $name(&mut self, $($arg: $ty),*) {
                self.term.$name($($arg),*);
            }
        )+
    };
}

/// Handler delegation. Five methods also update observed state: `set_private_mode`,
/// `unset_private_mode`, and `reset_state` observe the alt bit (RIS exits the alt
/// screen too, and also resets the program status); `set_title` observes title
/// ownership; discard a staged title in `input`. `push_title`/`pop_title` maintain
/// the shadow stack because the backend's pop restores through its own internal
/// `set_title`, which never re-enters this wrapper.
impl Handler for ObservedTerm<'_> {
    fn set_title(&mut self, a0: Option<String>) {
        self.term.set_title(a0.clone());
        self.observe_title(a0);
    }
    delegate! {
        set_cursor_style(a0: Option<vt::CursorStyle>);
        set_cursor_shape(a0: vt::CursorShape);
    }
    fn input(&mut self, a0: char) {
        self.term.input(a0);
        // Discard a staged primary-screen title on printable output.
        self.alt_title.staged_title = None;
    }
    delegate! {
        goto(a0: i32, a1: usize);
        goto_line(a0: i32);
        goto_col(a0: usize);
        insert_blank(a0: usize);
        move_up(a0: usize);
        move_down(a0: usize);
        identify_terminal(a0: Option<char>);
        device_status(a0: usize);
        move_forward(a0: usize);
        move_backward(a0: usize);
        move_down_and_cr(a0: usize);
        move_up_and_cr(a0: usize);
        put_tab(a0: u16);
        backspace();
        carriage_return();
        linefeed();
        bell();
        substitute();
        newline();
        set_horizontal_tabstop();
        scroll_up(a0: usize);
        scroll_down(a0: usize);
        insert_blank_lines(a0: usize);
        delete_lines(a0: usize);
        erase_chars(a0: usize);
        delete_chars(a0: usize);
        move_backward_tabs(a0: u16);
        move_forward_tabs(a0: u16);
        save_cursor_position();
        restore_cursor_position();
        clear_line(a0: vt::LineClearMode);
        clear_screen(a0: vt::ClearMode);
        clear_tabs(a0: vt::TabulationClearMode);
        set_tabs(a0: u16);
    }
    fn reset_state(&mut self) {
        let was = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.term.reset_state();
        self.observe_alt(was);
        // RIS clears the backend title and title stack without separate
        // handler events. The captured title remains epoch-gated.
        self.alt_title.raw_title = None;
        self.alt_title.title_stack.clear();
        self.alt_title.staged_title = None;
        self.alt_title.primary_title = None;
        // RIS also ends whatever program set the status, and restarts the
        // `id=` rule for the next one.
        self.program_status.reset();
    }
    delegate! {
        reverse_index();
        terminal_attribute(a0: vt::Attr);
        set_mode(a0: vt::Mode);
        unset_mode(a0: vt::Mode);
        report_mode(a0: vt::Mode);
    }
    fn set_private_mode(&mut self, a0: vt::PrivateMode) {
        let was = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.term.set_private_mode(a0);
        self.observe_alt(was);
    }
    fn unset_private_mode(&mut self, a0: vt::PrivateMode) {
        let was = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.term.unset_private_mode(a0);
        self.observe_alt(was);
    }
    delegate! {
        report_private_mode(a0: vt::PrivateMode);
        set_scrolling_region(a0: usize, a1: Option<usize>);
        set_keypad_application_mode();
        unset_keypad_application_mode();
        set_active_charset(a0: vt::CharsetIndex);
        configure_charset(a0: vt::CharsetIndex, a1: vt::StandardCharset);
        set_color(a0: usize, a1: vt::Rgb);
        dynamic_color_sequence(a0: String, a1: usize, a2: &str);
        reset_color(a0: usize);
    }
    /// Capture supported OSC 52 stores while preserving their selector. The
    /// [`MARKER_SELECTOR`] selector is an OSC 7501 record's marker: apply the
    /// record now, stamped with the screen vte has reached.
    fn clipboard_store(&mut self, a0: u8, a1: &[u8]) {
        if a0 == MARKER_SELECTOR {
            if let Some(record) = self.in_flight.take(a1) {
                let stamp = self
                    .term
                    .mode()
                    .contains(TermMode::ALT_SCREEN)
                    .then_some(self.alt_title.epoch);
                self.program_status.apply(record, stamp);
            }
            return;
        }
        // Ignore unsupported selectors; the dispatcher maps an empty one to `c`.
        let Some(selector) = ClipboardKind::from_selector(&[a0]) else {
            return;
        };
        // Accept padded standard base64 containing UTF-8 text.
        let Ok(bytes) = B64.decode(a1) else { return };
        let Ok(text) = String::from_utf8(bytes) else {
            return;
        };
        // Retain only the most recent value for this selector, including on overflow.
        self.clipboard.stores.retain(|(k, _)| *k != selector);
        if text.len() > CLIPBOARD_STORE_MAX_BYTES {
            self.clipboard.oversized_len = Some(text.len());
            return;
        }
        self.clipboard.stores.push((selector, text));
    }
    delegate! {
        // The configured terminal policy denies clipboard loads.
        clipboard_load(a0: u8, a1: &str);
        decaln();
    }
    fn push_title(&mut self) {
        self.term.push_title();
        // Mirror the backend's bounded push of its current raw title.
        if self.alt_title.title_stack.len() >= TITLE_STACK_SHADOW_MAX {
            self.alt_title.title_stack.remove(0);
        }
        self.alt_title
            .title_stack
            .push(self.alt_title.raw_title.clone());
    }
    fn pop_title(&mut self) {
        self.term.pop_title();
        // Replay the pop against the shadow: the restored value is a title
        // event in every sense (a popped `None` is a reset).
        if let Some(popped) = self.alt_title.title_stack.pop() {
            self.observe_title(popped);
        }
    }
    delegate! {
        text_area_size_pixels();
        text_area_size_chars();
        set_hyperlink(a0: Option<vt::Hyperlink>);
        set_mouse_cursor_icon(a0: vt::cursor_icon::CursorIcon);
        report_keyboard_mode();
        push_keyboard_mode(a0: vt::KeyboardModes);
        pop_keyboard_modes(a0: u16);
        set_keyboard_mode(a0: vt::KeyboardModes, a1: vt::KeyboardModesApplyBehavior);
        set_modify_other_keys(a0: vt::ModifyOtherKeys);
        report_modify_other_keys();
        set_scp(a0: vt::ScpCharPath, a1: vt::ScpUpdateMode);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alacritty_terminal::{
        index::Column,
        term::cell::Flags,
        vte::ansi::{Color, NamedColor},
    };

    use super::*;
    use crate::terminal::program_status::{Kind, State};

    /// Accept only advertised response shapes; reject other backend responses,
    /// malformed variants, and unknown strings.
    #[test]
    fn probe_allowlist_forwards_only_the_advertised_shapes() {
        // Allowed: CPR, DSR-5 ok, primary DA.
        assert!(allowed_probe_response("\x1b[1;1R"));
        assert!(allowed_probe_response("\x1b[24;80R"));
        assert!(allowed_probe_response("\x1b[0n"));
        assert!(allowed_probe_response("\x1b[?6c"));
        assert!(allowed_probe_response("\x1b[?62;22c"));

        // Denied: other backend response classes.
        assert!(!allowed_probe_response("\x1b[>0;2606;1c")); // secondary DA
        assert!(!allowed_probe_response("\x1b[?1u")); // kitty keyboard report
        assert!(!allowed_probe_response("\x1b[?2026;2$y")); // DECRPM, private
        assert!(!allowed_probe_response("\x1b[4;2$y")); // DECRPM, ANSI
        assert!(!allowed_probe_response("\x1b[8;40;120t")); // window size

        // Denied: OSC-shaped replies (color/clipboard) and DCS.
        assert!(!allowed_probe_response("\x1b]4;1;rgb:aa/bb/cc\x1b\\"));
        assert!(!allowed_probe_response("\x1b]52;c;aGk=\x07"));
        assert!(!allowed_probe_response("\x1bP>|term 1.0\x1b\\"));

        // Denied: malformed near-misses of allowed shapes.
        assert!(!allowed_probe_response("\x1b[1R")); // CPR needs two fields
        assert!(!allowed_probe_response("\x1b[1;2;3R"));
        assert!(!allowed_probe_response("\x1b[;1R"));
        assert!(!allowed_probe_response("\x1b[?c")); // DA needs params
        assert!(!allowed_probe_response("\x1b[?6xc"));

        // Denied: arbitrary unknown responses.
        assert!(!allowed_probe_response("\x1b[?9999;42z"));
        assert!(!allowed_probe_response("unrecognized"));
        assert!(!allowed_probe_response(""));
    }

    /// End to end through `process`: the queries fleetcom answers produce
    /// exactly their replies, nothing more.
    #[test]
    fn allowed_probe_queries_are_answered() {
        let mut emu = Emulator::new(24, 80, 0);
        // CPR reports the parse-time cursor position, 1-based.
        assert!(emu.process(b"ab").is_empty());
        assert_eq!(emu.process(b"\x1b[6n"), vec!["\x1b[1;3R".to_string()]);
        // DSR 5: status ok.
        assert_eq!(emu.process(b"\x1b[5n"), vec!["\x1b[0n".to_string()]);
        // Primary DA, both spellings.
        assert_eq!(emu.process(b"\x1b[c"), vec!["\x1b[?6c".to_string()]);
        assert_eq!(emu.process(b"\x1b[0c"), vec!["\x1b[?6c".to_string()]);
    }

    /// End to end through `process`: queries outside the contract produce
    /// nothing, even though the backend generates replies for them.
    #[test]
    fn denied_probe_queries_are_silenced() {
        let mut emu = Emulator::new(24, 80, 0);
        // Secondary DA: backend replies, allowlist drops it.
        assert!(emu.process(b"\x1b[>c").is_empty());
        // DECRQM in both forms: DECRPM replies dropped.
        assert!(emu.process(b"\x1b[?2026$p").is_empty());
        assert!(emu.process(b"\x1b[4$p").is_empty());
        // Window-size report dropped.
        assert!(emu.process(b"\x1b[18t").is_empty());
        // Kitty keyboard query: disabled in config, no reply generated; the
        // allowlist would drop the `ESC[?...u` shape regardless.
        assert!(emu.process(b"\x1b[?u").is_empty());
    }

    /// An OSC 52 store is captured without a probe reply and drains once.
    #[test]
    fn osc52_store_is_captured_and_drains_once() {
        let mut emu = Emulator::new(4, 20, 0);
        assert!(
            emu.process(b"\x1b]52;c;aGVsbG8=\x07").is_empty(),
            "a store is not a probe reply"
        );
        let drained = emu.drain_clipboard();
        assert_eq!(
            drained.stores,
            vec![(ClipboardKind::Clipboard, "hello".to_string())]
        );
        assert_eq!(drained.oversized_len, None);
        let again = emu.drain_clipboard();
        assert!(again.stores.is_empty(), "a drain empties the buffer");
        assert_eq!(again.oversized_len, None);
    }

    /// Primary and selection stores remain distinct.
    #[test]
    fn osc52_p_and_s_selectors_stay_distinct() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;p;YQ==\x07\x1b]52;s;Yg==\x07");
        assert_eq!(
            emu.drain_clipboard().stores,
            vec![
                (ClipboardKind::Primary, "a".to_string()),
                (ClipboardKind::Selection, "b".to_string()),
            ]
        );
    }

    /// An empty OSC 52 selector targets the system clipboard.
    #[test]
    fn osc52_empty_selector_defaults_to_clipboard() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;;aGk=\x07");
        assert_eq!(
            emu.drain_clipboard().stores,
            vec![(ClipboardKind::Clipboard, "hi".to_string())]
        );
    }

    /// Unsupported OSC 52 selectors are ignored.
    #[test]
    fn osc52_unknown_selectors_drop() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;q;aGk=\x07");
        emu.process(b"\x1b]52;0;aGk=\x07");
        let drained = emu.drain_clipboard();
        assert!(drained.stores.is_empty());
        assert_eq!(drained.oversized_len, None);
    }

    /// Only the latest store for each selector is retained.
    #[test]
    fn osc52_last_store_wins_per_kind() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;c;Zmlyc3Q=\x07\x1b]52;c;c2Vjb25k\x07");
        assert_eq!(
            emu.drain_clipboard().stores,
            vec![(ClipboardKind::Clipboard, "second".to_string())]
        );
    }

    /// Different selectors buffer independently and drain in arrival order.
    #[test]
    fn osc52_kinds_buffer_independently() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;s;c2Vs\x07\x1b]52;p;cHJp\x07\x1b]52;c;Y2xpcA==\x07");
        assert_eq!(
            emu.drain_clipboard().stores,
            vec![
                (ClipboardKind::Selection, "sel".to_string()),
                (ClipboardKind::Primary, "pri".to_string()),
                (ClipboardKind::Clipboard, "clip".to_string()),
            ]
        );
    }

    /// Invalid base64, clear requests, and non-UTF-8 payloads are ignored.
    #[test]
    fn osc52_invalid_base64_and_clear_buffer_nothing() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;c;%%%\x07");
        emu.process(b"\x1b]52;c;!\x07");
        // "/w==" decodes to 0xFF: valid base64, invalid UTF-8.
        emu.process(b"\x1b]52;c;/w==\x07");
        let drained = emu.drain_clipboard();
        assert!(drained.stores.is_empty());
        assert_eq!(drained.oversized_len, None);
    }

    /// OSC 52 clipboard queries are denied without a reply.
    #[test]
    fn osc52_query_is_denied_without_a_reply() {
        let mut emu = Emulator::new(4, 20, 0);
        assert!(emu.process(b"\x1b]52;c;?\x07").is_empty());
        let drained = emu.drain_clipboard();
        assert!(drained.stores.is_empty());
        assert_eq!(drained.oversized_len, None);
    }

    /// ST-terminated OSC 52 stores are captured.
    #[test]
    fn osc52_st_terminated_store_is_captured() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;c;aGVsbG8=\x1b\\");
        assert_eq!(
            emu.drain_clipboard().stores,
            vec![(ClipboardKind::Clipboard, "hello".to_string())]
        );
    }

    /// Clear the selector and record its length on an oversized store.
    #[test]
    fn osc52_oversized_store_supersedes_its_kind_and_records_length() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;c;aGVsbG8=\x07");
        emu.process(b"\x1b]52;s;c2Vs\x07");
        emu.process(b"\x1b]52;p;cHJp\x07");
        // This payload decodes to two bytes over the cap.
        let reps = CLIPBOARD_STORE_MAX_BYTES / 3 + 1;
        let payload = "YWFh".repeat(reps);
        emu.process(format!("\x1b]52;c;{payload}\x07").as_bytes());
        let drained = emu.drain_clipboard();
        assert_eq!(
            drained.stores,
            vec![
                (ClipboardKind::Selection, "sel".to_string()),
                (ClipboardKind::Primary, "pri".to_string()),
            ],
            "the drop clears its own selector's slot and no other"
        );
        assert_eq!(drained.oversized_len, Some(reps * 3));
    }

    /// The stall the flush hook exists for: BSU plus a partial frame, then
    /// silence. The buffered frame must stay invisible while the timeout is
    /// pending (the hook must not tear an in-flight frame) and flush once the
    /// hook runs after expiry.
    #[test]
    fn stalled_sync_update_flushes_after_timeout() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"before\x1b[?2026hafter");
        assert!(emu.contents().contains("before"));
        assert!(
            !emu.contents().contains("after"),
            "sync update must buffer the frame"
        );

        // Not expired yet: the hook must not flush.
        assert!(emu.flush_expired_sync().is_empty());
        assert!(!emu.contents().contains("after"));

        // vte's sync timeout is 150 ms; wait it out, then flush.
        std::thread::sleep(Duration::from_millis(200));
        emu.flush_expired_sync();
        assert!(
            emu.contents().contains("after"),
            "expired sync must flush the buffered frame"
        );

        // The emulator parses normally after the forced flush.
        emu.process(b" and on");
        assert!(emu.contents().contains("and on"));
    }

    /// BSU followed by output and no ESU leaves a buffered frame at EOF.
    /// `finish_output` must apply it without waiting for the sync timeout and
    /// leave an emulator with no open frame unchanged.
    #[test]
    fn finish_output_lands_an_open_sync_frame() {
        let mut emu = Emulator::new(4, 20, 0);
        assert!(
            emu.finish_output().is_empty(),
            "no open frame: the parser must not be touched"
        );

        emu.process(b"before\x1b[?2026hafter");
        assert!(
            !emu.contents().contains("after"),
            "premise: the unclosed frame buffers the text"
        );
        emu.finish_output();
        assert!(
            emu.contents().contains("after"),
            "finish_output must land the frame with the timeout still pending"
        );

        // Applying the buffered frame must leave the parser usable.
        emu.process(b" and on");
        assert!(emu.contents().contains("and on"));
    }

    /// Mouse modes follow the most recent DECSET, return to none
    /// when unset, and keep 1005 and 1006 mutually exclusive.
    #[test]
    fn mouse_modes_map_to_termmode_bits() {
        let mut emu = Emulator::new(24, 80, 0);
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::None);
        emu.process(b"\x1b[?1000h");
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::PressRelease);
        emu.process(b"\x1b[?1002h");
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::ButtonMotion);
        emu.process(b"\x1b[?1003h");
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::AnyMotion);
        emu.process(b"\x1b[?1003l");
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::None);

        assert_eq!(
            emu.mouse_protocol_encoding(),
            MouseProtocolEncoding::Default
        );
        emu.process(b"\x1b[?1005h");
        assert_eq!(emu.mouse_protocol_encoding(), MouseProtocolEncoding::Utf8);
        emu.process(b"\x1b[?1006h");
        assert_eq!(emu.mouse_protocol_encoding(), MouseProtocolEncoding::Sgr);
        emu.process(b"\x1b[?1006l");
        assert_eq!(
            emu.mouse_protocol_encoding(),
            MouseProtocolEncoding::Default
        );
    }

    /// DECSET 9 (X10 press-only) is not modeled, so an X10-only child gets no
    /// mouse reports.
    #[test]
    fn x10_decset9_is_not_modeled() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.process(b"\x1b[?9h");
        assert_eq!(emu.mouse_protocol_mode(), MouseProtocolMode::None);
    }

    /// The wheel-as-arrows gate requires the alternate screen and DECSET
    /// 1007, which defaults on.
    #[test]
    fn alternate_scroll_requires_alt_screen_and_1007() {
        let mut emu = Emulator::new(24, 80, 0);
        assert!(!emu.alternate_scroll(), "primary screen never gates open");
        emu.process(b"\x1b[?1049h");
        assert!(emu.alternate_scroll(), "1007 defaults on");
        emu.process(b"\x1b[?1007l");
        assert!(!emu.alternate_scroll(), "the child's veto must stick");
        emu.process(b"\x1b[?1007h");
        assert!(emu.alternate_scroll());
        emu.process(b"\x1b[?1049l");
        assert!(!emu.alternate_scroll(), "leaving the alt screen closes it");
    }

    /// The clamp contract `scroll_view` relies on: deltas are capped at
    /// retained history in both directions, `Top` is the oldest stored row,
    /// `Live` is offset 0.
    #[test]
    fn scrollback_clamps_to_retained_history() {
        let mut emu = Emulator::new(4, 10, 100);
        for i in 0..12 {
            emu.process(format!("l{i}\r\n").as_bytes());
        }
        // 12 newlines on a 4-row screen, cursor starting at the top: the
        // first 3 move the cursor, the remaining 9 scroll rows into history.
        emu.scroll(ScrollAction::Top);
        assert_eq!(emu.scrollback(), 9);
        assert!(
            emu.contents().starts_with("l0"),
            "the oldest stored row must be displayed"
        );
        emu.scroll(ScrollAction::Down(6));
        assert_eq!(emu.scrollback(), 3);
        emu.scroll(ScrollAction::Up(10_000));
        assert_eq!(emu.scrollback(), 9, "over-scroll clamps at history");
        emu.scroll(ScrollAction::Down(10_000));
        assert_eq!(emu.scrollback(), 0, "under-scroll clamps at live");
        emu.scroll(ScrollAction::Up(2));
        assert_eq!(emu.scrollback(), 2);
        emu.scroll(ScrollAction::Live);
        assert_eq!(emu.scrollback(), 0);
    }

    /// Top-anchored region scrollback remains reachable after shrinking and
    /// regrowing the grid, while new output continues to accumulate.
    #[test]
    fn region_scrolled_history_survives_resize() {
        let mut emu = Emulator::new(40, 120, 2000);
        for i in 1..=20 {
            emu.process(format!("\x1b[{i};1Hseed {i:02}").as_bytes());
        }
        // Insert history through newlines at a top-anchored region's bottom.
        emu.process(b"\x1b[1;20r\x1b[20;1H");
        for i in 1..=30 {
            emu.process(format!("\r\nhist {i:02}").as_bytes());
        }
        emu.process(b"\x1b[r");
        emu.scroll(ScrollAction::Top);
        assert_eq!(emu.scrollback(), 30);
        assert!(
            emu.contents().starts_with("seed 01"),
            "oldest region-scrolled row heads the history"
        );
        emu.scroll(ScrollAction::Live);

        // Shrink, then keep inserting at the new geometry. Row counts shift
        // with reflow (shrinking parks the excess viewport rows in history),
        // so assert reachability and monotonic growth, not exact totals.
        emu.resize(30, 100);
        emu.process(b"\x1b[1;15r\x1b[15;1H");
        for i in 1..=20 {
            emu.process(format!("\r\nmore {i:02}").as_bytes());
        }
        emu.process(b"\x1b[r");
        emu.scroll(ScrollAction::Top);
        let after_shrink = emu.scrollback();
        assert!(
            after_shrink >= 50,
            "history keeps accumulating at the new size: {after_shrink}"
        );
        assert!(
            emu.contents().starts_with("seed 01"),
            "pre-resize history remains reachable"
        );

        // Growing back must not orphan anything either.
        emu.scroll(ScrollAction::Live);
        emu.resize(40, 120);
        emu.scroll(ScrollAction::Top);
        assert!(
            emu.contents().contains("seed 01"),
            "history survives the round trip"
        );
        let live = {
            emu.scroll(ScrollAction::Live);
            emu.contents()
        };
        assert!(
            live.contains("more 20"),
            "the newest insertion is on the live screen"
        );
    }

    /// Total zero-width characters retained across the viewport and history.
    fn total_zerowidth(emu: &Emulator) -> usize {
        let grid = emu.term.grid();
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32 - 1;
        (top..=bottom)
            .flat_map(|line| grid[Line(line)][..].iter())
            .map(|cell| cell.zerowidth().map_or(0, <[char]>::len))
            .sum()
    }

    /// A full interval of combining marks on one cell is capped before
    /// `process` returns.
    #[test]
    fn zerowidth_spam_on_one_cell_is_capped() {
        let mut emu = Emulator::new(4, 10, 0);
        emu.process(b"a");
        // U+0301 is two UTF-8 bytes, making this chunk one full interval.
        let chunk = "\u{0301}".repeat(SWEEP_INTERVAL_BYTES / 2);

        emu.process(chunk.as_bytes());
        let len = emu.term.grid()[Line(0)][Column(0)]
            .zerowidth()
            .map_or(0, <[char]>::len);
        assert!(
            len <= MAX_ZEROWIDTH,
            "hot cell retains {len} marks after process returned"
        );

        // A second interval on the same cell is capped independently.
        emu.process(chunk.as_bytes());
        assert!(
            total_zerowidth(&emu) <= MAX_ZEROWIDTH,
            "marks retained beyond the single spammed cell"
        );
    }

    /// A scan caps combining marks in every cell across a populated row.
    #[test]
    fn zerowidth_spray_across_cells_is_capped() {
        use std::fmt::Write as _;
        let mut emu = Emulator::new(4, 80, 0);
        let marks = "\u{0301}".repeat(2048);
        let mut payload = String::new();
        for col in 1..=80 {
            let _ = write!(payload, "\x1b[2;{col}Hx");
            payload.push_str(&marks);
        }
        assert!(
            payload.len() >= SWEEP_INTERVAL_BYTES,
            "payload must cross the sweep interval in one call"
        );
        emu.process(payload.as_bytes());

        let grid = emu.term.grid();
        for col in 0..80 {
            let z = grid[Line(1)][Column(col)]
                .zerowidth()
                .expect("sprayed cell lost its marks entirely");
            // At the cap, keep the first marks without clearing the cell.
            assert_eq!(z.len(), MAX_ZEROWIDTH, "column {col}");
            assert!(z.iter().all(|&m| m == '\u{0301}'));
        }
        assert!(total_zerowidth(&emu) <= 80 * MAX_ZEROWIDTH);
    }

    /// A scan triggered by unrelated output preserves an under-limit styled
    /// cluster and all of its cell attributes.
    #[test]
    fn legitimate_cluster_survives_sweep_untouched() {
        let mut emu = Emulator::new(4, 80, 0);
        let cluster = "\x1b]8;;https://example.com\x1b\\\
                       \x1b[1;4;31;44m\x1b[58;5;42m\
                       e\u{0301}\u{0302}\u{0304}\
                       \x1b[0m\x1b]8;;\x1b\\";
        emu.process(cluster.as_bytes());

        // Use CUP to keep filler on row 2 while supplying enough bytes for a scan.
        let filler = format!("\x1b[2;1H{}", "x".repeat(64)).repeat(1024);
        let mut fed = cluster.len();
        while fed < SWEEP_INTERVAL_BYTES {
            emu.process(filler.as_bytes());
            fed += filler.len();
        }

        let cell = &emu.term.grid()[Line(0)][Column(0)];
        assert_eq!(cell.c, 'e');
        assert_eq!(
            cell.zerowidth(),
            Some(&['\u{0301}', '\u{0302}', '\u{0304}'][..])
        );
        assert_eq!(cell.fg, Color::Named(NamedColor::Red));
        assert_eq!(cell.bg, Color::Named(NamedColor::Blue));
        assert!(cell.flags.contains(Flags::BOLD | Flags::UNDERLINE));
        assert_eq!(cell.underline_color(), Some(Color::Indexed(42)));
        assert_eq!(
            cell.hyperlink().map(|h| h.uri().to_owned()),
            Some("https://example.com".to_owned())
        );
    }

    /// A scan also caps a cell that entered scrollback before the threshold.
    #[test]
    fn history_cells_are_swept() {
        let mut emu = Emulator::new(4, 10, 100);
        // This oversized cluster remains below the scan threshold.
        let spam = format!("h{}", "\u{0301}".repeat(4096));
        emu.process(spam.as_bytes());
        emu.process(b"\r\n\r\n\r\n\r\n\r\n\r\n");

        // Confirm that the oversized cell reached history before the scan.
        let find_h = |emu: &Emulator| -> (i32, usize) {
            let grid = emu.term.grid();
            let top = -(grid.history_size() as i32);
            (top..0)
                .find_map(|line| {
                    let cell = &grid[Line(line)][Column(0)];
                    (cell.c == 'h').then(|| (line, cell.zerowidth().map_or(0, <[char]>::len)))
                })
                .expect("spammed row must be in history")
        };
        let (line, len) = find_h(&emu);
        assert!(line < 0);
        assert_eq!(len, 4096, "excess must predate the sweep");

        // Use CUP to keep filler on the last row without changing the history position.
        let filler = "\x1b[4;1Hxxxxxxxx".repeat(1024);
        let mut fed = spam.len() + 12;
        while fed < SWEEP_INTERVAL_BYTES {
            emu.process(filler.as_bytes());
            fed += filler.len();
        }

        let (line_after, len_after) = find_h(&emu);
        assert_eq!(line_after, line, "row must not have moved");
        assert_eq!(len_after, MAX_ZEROWIDTH);
    }

    /// C0, DEL, and C1 controls are stripped from titles.
    #[test]
    fn sanitize_strips_c0_and_c1_controls() {
        assert_eq!(sanitize_title("a\x07b\x1bc\u{7f}d\u{9b}e"), "abcde");
        assert_eq!(sanitize_title("\x01\x02\x03"), "");
    }

    /// Each bidi formatting control is stripped individually: the fixed set
    /// the sanitizer names, not a general `Cf` sweep.
    #[test]
    fn sanitize_strips_each_bidi_control() {
        let bidi = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        for c in bidi {
            assert_eq!(
                sanitize_title(&format!("a{c}b")),
                "ab",
                "U+{:04X}",
                c as u32
            );
        }
    }

    /// ZWJ (U+200D) must survive: it is format-category like the bidi
    /// controls, but stripping it would break joined emoji.
    #[test]
    fn sanitize_preserves_zwj_sequences() {
        let technologist = "\u{1F469}\u{200D}\u{1F4BB}";
        assert_eq!(sanitize_title(technologist), technologist);
    }

    /// Whitespace runs collapse to one space and the ends are trimmed.
    #[test]
    fn sanitize_collapses_and_trims_whitespace() {
        assert_eq!(sanitize_title("  a \t\r\n b  "), "a b");
        assert_eq!(sanitize_title(" \t "), "");
    }

    /// The byte cap cannot split a UTF-8 sequence: 512 is not a multiple of
    /// three, so a stream of three-byte chars must cut at the previous
    /// boundary.
    #[test]
    fn sanitize_caps_on_a_char_boundary() {
        let long = "\u{20AC}".repeat(200); // 600 bytes of '€'
        let out = sanitize_title(&long);
        assert!(out.len() <= TITLE_MAX_BYTES);
        assert_eq!(out.len(), 510);
        assert_eq!(out.chars().count(), 170);
    }

    /// Within one chunk only the last title event matters; an empty OSC title
    /// and a `ResetTitle` (title-stack pop, CSI 23 t) both unset the capture
    /// rather than freezing the previous one.
    #[test]
    fn empty_title_and_reset_unset_the_capture() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;first\x07\x1b]0;second\x07");
        assert_eq!(emu.title(), Some("second"), "last event of a chunk wins");
        emu.process(b"\x1b]0;\x07");
        assert_eq!(emu.title(), None, "an empty title clears, never blanks");

        // CSI 22 t pushes the pre-title state (no title); popping it back
        // with CSI 23 t makes the backend emit ResetTitle.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[22t");
        emu.process(b"\x1b]0;named\x07");
        assert_eq!(emu.title(), Some("named"));
        emu.process(b"\x1b[23t");
        assert_eq!(emu.title(), None, "ResetTitle must unset the capture");
    }

    /// A title immediately before alt-screen entry is promoted from staging
    /// into the new epoch when no glyph intervenes.
    #[test]
    fn title_entering_alt_in_one_chunk_is_honored() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;app\x07\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 1);
        assert_eq!(emu.title(), Some("app"));
    }

    /// Discard a staged title on printable primary-screen output; retain it across
    /// control-only traffic for the next alternate-screen entry.
    #[test]
    fn title_before_alt_entry_in_a_prior_chunk_expires() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;shell\x07");
        assert_eq!(emu.title(), Some("shell"));
        emu.process(b"$ make\r\n");
        emu.process(b"\x1b[?1049h");
        assert_eq!(
            emu.title(),
            None,
            "printed output disclaimed the staged title"
        );
    }

    /// A leave and re-entry expires the first alternate-screen epoch's title,
    /// independent of how the bytes are split across reads.
    #[test]
    fn in_alt_title_expires_across_a_bounce_on_any_read_boundary() {
        for split in [false, true] {
            let mut emu = Emulator::new(4, 20, 0);
            emu.process(b"\x1b[?1049hui");
            assert_eq!(emu.alt_epoch(), 1);
            if split {
                emu.process(b"\x1b]0;first\x07");
                emu.process(b"\x1b[?1049l\x1b[?1049h");
            } else {
                emu.process(b"\x1b]0;first\x07\x1b[?1049l\x1b[?1049h");
            }
            assert_eq!(emu.alt_epoch(), 2, "split={split}");
            assert_eq!(
                emu.title(),
                None,
                "split={split}: A's title must not label B"
            );
        }
    }

    /// grok's announce shape: a primary-screen title, a control-only gap (clears and
    /// cursor moves), then the alt entry. Accept on either read boundary: staging is
    /// retained across control traffic.
    #[test]
    fn staged_title_survives_a_control_only_gap_into_the_entry() {
        for split in [false, true] {
            let mut emu = Emulator::new(4, 20, 0);
            if split {
                emu.process(b"\x1b]0;grok\x07\x1b[2J\x1b[H");
                emu.process(b"\x1b[?1049h");
            } else {
                emu.process(b"\x1b]0;grok\x07\x1b[2J\x1b[H\x1b[?1049h");
            }
            assert_eq!(emu.alt_epoch(), 1, "split={split}");
            assert_eq!(emu.title(), Some("grok"), "split={split}");
        }
    }

    /// Discard the staged title after one printed glyph between a primary-screen title
    /// and alternate-screen entry: do not associate a shell prompt title with the next
    /// app.
    #[test]
    fn staged_title_is_disclaimed_by_a_single_glyph() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;shell\x07x\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 1);
        assert_eq!(emu.title(), None);
    }

    /// A primary-screen title between two alternate-screen sessions stages
    /// into the second session when no printable output intervenes.
    #[test]
    fn inter_app_title_with_no_glyphs_stages_into_the_next_app() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?1049hui A");
        emu.process(b"\x1b[?1049l\x1b]0;handoff\x07\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 2);
        assert_eq!(emu.title(), Some("handoff"));
    }

    /// Advance the epoch and expire prior titles on each alt entry. Retain the epoch
    /// and its title on exit.
    #[test]
    fn each_alt_entry_advances_the_epoch() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;one\x07\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 1);
        emu.process(b"\x1b[?1049l");
        assert_eq!(emu.alt_epoch(), 1, "leaving must not advance the epoch");
        assert_eq!(emu.title(), Some("one"), "epoch still current after exit");
        emu.process(b"\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 2);
        assert_eq!(emu.title(), None, "re-entry expires the previous title");
    }

    /// A title followed by leaving the alt screen: the title event fires while the alt
    /// screen is still active, capturing into the current epoch, and the epoch is
    /// retained on exit, so the title remains valid.
    #[test]
    fn title_just_before_alt_exit_stays_honored() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 1);
        emu.process(b"\x1b]0;done\x07\x1b[?1049l");
        assert!(!emu.alternate_screen());
        assert_eq!(emu.title(), Some("done"));
    }

    /// Clear the staged title on printable output; keep the retained title.
    #[test]
    fn primary_title_survives_the_printable_output_that_disclaims_staging() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;omp\x07");
        assert_eq!(emu.title(), Some("omp"), "premise: the announce staged");
        assert_eq!(emu.primary_title(), Some("omp"));
        emu.process(b"$ ls\r\n");
        assert_eq!(emu.title(), None, "staged: disclaimed by printed output");
        assert_eq!(emu.primary_title(), Some("omp"), "retained: survives it");
    }

    /// Replace the retained title with the latest nonempty primary-screen title.
    #[test]
    fn primary_title_is_overwritten_by_a_newer_announce() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process("\x1b]0;\u{3c0} >\x07build output\r\n".as_bytes());
        assert_eq!(emu.primary_title(), Some("\u{3c0} >"));
        emu.process("\x1b]0;\u{3c0} > check\x07".as_bytes());
        assert_eq!(emu.primary_title(), Some("\u{3c0} > check"));
    }

    /// Clear the retained primary-screen title on empty title or RIS.
    #[test]
    fn empty_announce_and_reset_clear_the_primary_title() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;codex\x07");
        assert_eq!(emu.primary_title(), Some("codex"));
        emu.process(b"\x1b]0;\x07");
        assert_eq!(emu.primary_title(), None, "an empty announce clears");

        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;codex\x07");
        emu.process(b"\x1bc");
        assert_eq!(emu.primary_title(), None, "RIS clears");
    }

    /// Keep the retained primary title across alternate-screen title changes.
    #[test]
    fn primary_title_is_unaffected_by_an_alt_round_trip() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]0;shell\x07\x1b[?1049h");
        assert_eq!(emu.alt_epoch(), 1);
        assert_eq!(emu.title(), Some("shell"), "premise: entry claimed staging");
        emu.process(b"\x1b]0;altapp\x07");
        assert_eq!(emu.title(), Some("altapp"));
        assert_eq!(
            emu.primary_title(),
            Some("shell"),
            "an in-alt announce must not touch the slot"
        );
        emu.process(b"\x1b[?1049l");
        assert_eq!(emu.primary_title(), Some("shell"));
    }

    /// The end-of-life landing runs the same bookkeeping as `process`: a title and alt
    /// entry buffered inside a never-closed ?2026 frame must count when applied in
    /// `finish_output`.
    #[test]
    fn finish_output_runs_the_advance_bookkeeping() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?2026h\x1b]0;app\x07\x1b[?1049hui");
        let rev = emu.revision();
        assert_eq!(emu.alt_epoch(), 0, "premise: the open frame buffers 1049h");
        assert_eq!(emu.title(), None, "premise: the open frame buffers OSC 0");
        emu.finish_output();
        assert_eq!(emu.revision(), rev + 1, "the landing is a grid advance");
        assert_eq!(emu.alt_epoch(), 1);
        assert_eq!(emu.title(), Some("app"));
    }

    /// Update the revision, alternate-screen epoch, and title when applying an expired
    /// synchronized frame.
    #[test]
    fn flush_expired_sync_runs_the_advance_bookkeeping() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?2026h\x1b]0;app\x07\x1b[?1049hui");
        let rev = emu.revision();
        std::thread::sleep(Duration::from_millis(200));
        emu.flush_expired_sync();
        assert_eq!(emu.revision(), rev + 1, "the landing is a grid advance");
        assert_eq!(emu.alt_epoch(), 1);
        assert_eq!(emu.title(), Some("app"));
    }

    /// The revision counts every `process` call; a landing hook that finds
    /// no open frame did not advance the grid and must not bump it.
    #[test]
    fn revision_is_monotonic_and_noop_landings_do_not_bump() {
        let mut emu = Emulator::new(4, 20, 0);
        assert_eq!(emu.revision(), 0);
        emu.process(b"a");
        assert_eq!(emu.revision(), 1);
        emu.process(b"b");
        assert_eq!(emu.revision(), 2);
        emu.flush_expired_sync();
        assert_eq!(emu.revision(), 2, "no open frame: nothing advanced");
        emu.finish_output();
        assert_eq!(emu.revision(), 2, "no open frame: nothing advanced");
    }

    /// A resize reflows the grid with no bytes arriving: revision-keyed
    /// pollers would otherwise carry a pre-resize snapshot indefinitely on
    /// a quiet task.
    #[test]
    fn resize_bumps_the_revision_without_bytes() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"hello\r\nworld");
        let before = emu.revision();
        emu.resize(6, 30);
        assert_eq!(emu.revision(), before + 1);
    }

    /// Snapshot the restored floor on alternate-screen exit before parsing following
    /// bytes, including bytes coalesced into the same read.
    #[test]
    fn alt_leave_floor_snapshots_the_restore() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"junk\r\n");
        assert_eq!(emu.alt_leave_floor(), None, "no exit yet");
        emu.process(b"\x1b[?1049halt body");
        emu.process(b"\x1b[?1049l");
        assert_eq!(emu.alt_leave_floor(), Some("junk"));

        emu.process(b"done\r\n");
        assert_eq!(
            emu.alt_leave_floor(),
            Some("junk"),
            "later chunks leave the snapshot alone"
        );
        assert_eq!(emu.live_floor(), "done");

        emu.process(b"\x1b[?1049halt again");
        emu.process(b"\x1b[?1049lcoalesced\r\n");
        assert_eq!(
            emu.alt_leave_floor(),
            Some("done"),
            "a coalesced read still snapshots at the mode event"
        );
        assert_eq!(emu.live_floor(), "coalesced");
    }

    /// `live_floor` reads the live grid's last non-blank row even while the
    /// viewport is scrolled back; `contents` follows the offset instead.
    #[test]
    fn live_floor_ignores_the_scrollback_offset() {
        let mut emu = Emulator::new(4, 10, 100);
        for i in 0..12 {
            emu.process(format!("l{i}\r\n").as_bytes());
        }
        emu.process(b"latest");
        assert_eq!(emu.live_floor(), "latest");
        emu.scroll(ScrollAction::Top);
        assert!(
            emu.contents().starts_with("l0"),
            "premise: the view shows history"
        );
        assert!(!emu.contents().contains("latest"));
        assert_eq!(
            emu.live_floor(),
            "latest",
            "the floor must not follow the view"
        );
    }

    /// A blank screen has no floor.
    #[test]
    fn live_floor_of_a_blank_screen_is_empty() {
        let emu = Emulator::new(4, 10, 0);
        assert_eq!(emu.live_floor(), "");
    }

    const QUERY_BEL: &str = "\x1b]7501;?\x07";
    const QUERY_ST: &str = "\x1b]7501;?\x1b\\";
    const IDLE: &[u8] = b"\x1b]7501;state=idle:app=claude-code\x07";
    const WORKING: &[u8] = b"\x1b]7501;state=working:app=claude-code\x07";
    const CLEAR: &[u8] = b"\x1b]7501;state=clear\x07";
    const TRUST: &[u8] =
        b"\x1b]7501;state=blocked:app=codex:kind=permission:id=startup/trust\x1b\\";
    const TRUST_CLEAR: &[u8] = b"\x1b]7501;state=clear:id=startup/trust\x1b\\";

    fn status(emu: &Emulator) -> Option<State> {
        emu.program_status().map(|s| s.state)
    }

    /// claude's requirement: a 7501 query and a DA1 in one chunk are answered
    /// in byte order, in both orders.
    #[test]
    fn osc7501_answer_keeps_byte_order_with_da1() {
        let mut emu = Emulator::new(4, 20, 0);
        assert_eq!(
            emu.process(b"\x1b]7501;?\x07\x1b[c"),
            vec![QUERY_BEL.to_string(), "\x1b[?6c".to_string()]
        );
        assert_eq!(
            emu.process(b"\x1b[c\x1b]7501;?\x07"),
            vec!["\x1b[?6c".to_string(), QUERY_BEL.to_string()]
        );
    }

    /// omp's launch write: two ST queries and its first record in one chunk.
    /// Each query is answered, in order, with ST.
    #[test]
    fn osc7501_two_queries_in_one_chunk_are_each_answered() {
        let mut emu = Emulator::new(4, 20, 0);
        let replies =
            emu.process(b"\x1b]7501;?\x1b\\\x1b]7501;?\x1b\\\x1b]7501;state=idle:app=omp\x1b\\");
        assert_eq!(replies, vec![QUERY_ST.to_string(), QUERY_ST.to_string()]);
        assert_eq!(status(&emu), Some(State::Idle));
    }

    /// A query split across reads is answered on the read that completes it,
    /// with the query's own terminator.
    #[test]
    fn osc7501_split_query_is_answered_on_completion() {
        let mut emu = Emulator::new(4, 20, 0);
        assert!(emu.process(b"\x1b]75").is_empty());
        assert_eq!(emu.process(b"01;?\x07ok"), vec![QUERY_BEL.to_string()]);
        // Split between the ESC and the backslash of ST.
        assert!(emu.process(b"\x1b]7501;?\x1b").is_empty());
        assert_eq!(emu.process(b"\\"), vec![QUERY_ST.to_string()]);
    }

    /// The answer leaves on arrival even inside an open `?2026` frame; vte
    /// answers the buffered DA1 only when the frame lands, which keeps the
    /// order.
    #[test]
    fn osc7501_query_inside_a_sync_frame_is_answered_on_arrival() {
        let mut emu = Emulator::new(4, 20, 0);
        assert_eq!(
            emu.process(b"\x1b[?2026h\x1b]7501;?\x07\x1b[c"),
            vec![QUERY_BEL.to_string()]
        );
        assert_eq!(emu.finish_output(), vec!["\x1b[?6c".to_string()]);
    }

    /// A record carries its state and sanitized `msg` through `process`.
    #[test]
    fn osc7501_record_sets_the_status() {
        let mut emu = Emulator::new(4, 20, 0);
        assert_eq!(emu.program_status(), None);
        let record = format!(
            "\x1b]7501;state=blocked:kind=question:app=omp:msg={}\x1b\\",
            B64.encode("Pick \u{202E} a  color")
        );
        assert!(emu.process(record.as_bytes()).is_empty());
        assert_eq!(
            emu.program_status(),
            Some(&ProgramStatus {
                state: State::Blocked(Some(Kind::Question)),
                msg: Some("Pick a color".to_string()),
            })
        );
        emu.process(WORKING);
        assert_eq!(
            emu.program_status(),
            Some(&ProgramStatus {
                state: State::Working,
                msg: None,
            }),
            "a later record replaces the whole status"
        );
    }

    /// Latch a `working` report at the record's byte position, with no preview
    /// resolution, and keep it through idle, done, clear, and RIS. An id-scoped record
    /// never sets it: only the main status carries `working`.
    #[test]
    fn osc7501_working_report_latches_past_rest_and_reset() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(IDLE);
        emu.process(TRUST);
        assert!(!emu.reported_working(), "idle and blocked are not turns");
        emu.process(WORKING);
        emu.process(IDLE);
        assert_eq!(status(&emu), Some(State::Idle));
        assert!(
            emu.reported_working(),
            "the turn outlives the working state"
        );
        emu.process(b"\x1b]7501;state=done:app=claude-code\x07");
        emu.process(CLEAR);
        emu.process(b"\x1bc");
        assert_eq!(status(&emu), None);
        assert!(
            emu.reported_working(),
            "neither clear nor RIS forgets the turn"
        );
    }

    /// An id-less `clear` removes the status.
    #[test]
    fn osc7501_clear_removes_the_status() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(WORKING);
        assert_eq!(status(&emu), Some(State::Working));
        emu.process(CLEAR);
        assert_eq!(status(&emu), None);
    }

    /// RIS removes the status, in byte order with records in the same chunk.
    #[test]
    fn osc7501_ris_removes_the_status() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(WORKING);
        emu.process(b"\x1bc");
        assert_eq!(status(&emu), None);

        emu.process(&[WORKING, b"\x1bc"].concat());
        assert_eq!(status(&emu), None, "RIS after the record");
        emu.process(&[b"\x1bc", IDLE].concat());
        assert_eq!(status(&emu), Some(State::Idle), "RIS before the record");
    }

    /// A status set on the alternate screen ends with that alt session: on
    /// exit, and on a new entry.
    #[test]
    fn osc7501_alt_status_expires_with_its_alt_session() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&[b"\x1b[?1049h", WORKING].concat());
        assert_eq!(status(&emu), Some(State::Working), "stamped after entry");
        emu.process(b"\x1b[?1049l");
        assert_eq!(status(&emu), None, "exit ends it");

        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?1049h");
        emu.process(WORKING);
        emu.process(b"\x1b[?1049l\x1b[?1049h");
        assert!(emu.alternate_screen());
        assert_eq!(status(&emu), None, "a new alt session does not inherit it");
    }

    /// A status set on the primary screen survives alt entry and exit.
    #[test]
    fn osc7501_primary_status_survives_alt_entry() {
        let mut emu = Emulator::new(4, 20, 0);
        // Same chunk: the record precedes the entry, so it is a primary one.
        emu.process(&[WORKING, b"\x1b[?1049h"].concat());
        assert_eq!(status(&emu), Some(State::Working));
        emu.process(b"\x1b[?1049l\x1b[?1049h");
        assert_eq!(status(&emu), Some(State::Working));
        emu.process(b"\x1b[?1049l");
        assert_eq!(status(&emu), Some(State::Working));
    }

    /// Resize, scrolling, and a sync-frame landing leave the status alone.
    #[test]
    fn osc7501_status_survives_resize_scroll_and_sync_landing() {
        let mut emu = Emulator::new(4, 20, 100);
        emu.process(b"\x1b[?1049h");
        emu.process(IDLE);
        emu.resize(10, 40);
        assert_eq!(status(&emu), Some(State::Idle));
        emu.process(b"\x1b[?1049l");
        emu.process(WORKING);
        for _ in 0..10 {
            emu.process(b"line\r\n");
        }
        emu.scroll(ScrollAction::Top);
        emu.resize(4, 20);
        assert_eq!(status(&emu), Some(State::Working));
        emu.process(b"\x1b[?2026hframe");
        emu.finish_output();
        assert_eq!(status(&emu), Some(State::Working));
    }

    /// codex's startup trust dialog, which exists only as an id-scoped
    /// record: it stands in for the main status until its `clear:id`.
    #[test]
    fn osc7501_startup_dialog_stands_in_until_cleared() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(TRUST);
        assert_eq!(status(&emu), Some(State::Blocked(Some(Kind::Permission))));
        emu.process(TRUST_CLEAR);
        assert_eq!(status(&emu), None);
    }

    /// The first id-less record replaces a held stand-in, and id-scoped
    /// records are ignored from then on.
    #[test]
    fn osc7501_first_main_record_ends_the_standins() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(TRUST);
        emu.process(b"\x1b]7501;state=idle:app=codex\x1b\\");
        assert_eq!(status(&emu), Some(State::Idle));
        emu.process(TRUST);
        assert_eq!(status(&emu), Some(State::Idle), "id-scoped blocked ignored");
        emu.process(TRUST_CLEAR);
        assert_eq!(status(&emu), Some(State::Idle));
    }

    /// claude's children: id-scoped records after the main `idle` change
    /// nothing, and id-scoped records other than `blocked`/`clear` never do.
    #[test]
    fn osc7501_children_after_the_main_record_are_ignored() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]7501;state=working:id=early\x07");
        assert_eq!(status(&emu), None, "an id-scoped working never stands in");
        emu.process(IDLE);
        let title = B64.encode("Run two sequential sleeps");
        let child = format!(
            "\x1b]7501;state=working:app=claude-code:id=a2609173522d49067:title={title}\x07"
        );
        emu.process(child.as_bytes());
        assert_eq!(status(&emu), Some(State::Idle));
        emu.process(b"\x1b]7501;state=blocked:kind=permission:id=a2609173522d49067\x07");
        assert_eq!(status(&emu), Some(State::Idle));
        emu.process(b"\x1b]7501;state=clear:id=a2609173522d49067\x07");
        assert_eq!(
            status(&emu),
            Some(State::Idle),
            "a child clear keeps the main"
        );
    }

    /// An id-less `clear` and RIS restart the `id=` rule: a second agent in
    /// the same PTY gets its startup dialogs too.
    #[test]
    fn osc7501_clear_and_ris_restart_the_id_rule() {
        for reset in [CLEAR, b"\x1bc"] {
            let mut emu = Emulator::new(4, 20, 0);
            emu.process(IDLE);
            emu.process(TRUST);
            assert_eq!(status(&emu), Some(State::Idle), "premise: rule engaged");
            emu.process(reset);
            emu.process(TRUST);
            assert_eq!(
                status(&emu),
                Some(State::Blocked(Some(Kind::Permission))),
                "{}",
                String::from_utf8_lossy(reset)
            );
        }
    }

    /// A stand-in set on the alternate screen expires with its alt session,
    /// like any other alt-stamped status.
    #[test]
    fn osc7501_alt_standin_expires_with_its_alt_session() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&[b"\x1b[?1049h", TRUST].concat());
        assert_eq!(status(&emu), Some(State::Blocked(Some(Kind::Permission))));
        emu.process(b"\x1b[?1049l");
        assert_eq!(status(&emu), None);
    }

    /// Records inside an open `?2026` frame apply at their byte position once
    /// the frame lands, after the RIS and alternate-screen switches before
    /// them and before the ones after them.
    #[test]
    fn osc7501_records_in_a_sync_frame_keep_their_byte_position() {
        let frame = |body: &[u8]| [b"\x1b[?2026h", body, b"\x1b[?2026l"].concat();

        // RIS then a record: the late RIS must not erase the record.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&frame(&[b"\x1bc", WORKING].concat()));
        assert_eq!(status(&emu), Some(State::Working), "RIS, then working");

        // A record then RIS: the RIS clears it.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&frame(&[WORKING, b"\x1bc"].concat()));
        assert_eq!(status(&emu), None, "working, then RIS");

        // Enter alt then a record: an alt status, gone at teardown.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&frame(&[b"\x1b[?1049h", WORKING].concat()));
        assert_eq!(
            status(&emu),
            Some(State::Working),
            "alt entry, then working"
        );
        emu.process(b"\x1b[?1049l");
        assert_eq!(status(&emu), None, "teardown ends the alt status");

        // Leave alt then a record: a primary status, current at once.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?1049h");
        emu.process(&frame(&[b"\x1b[?1049l", WORKING].concat()));
        assert_eq!(status(&emu), Some(State::Working), "alt exit, then working");

        // A record then leave alt: stamped with the alt session it ends with.
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b[?1049h");
        emu.process(&frame(&[WORKING, b"\x1b[?1049l"].concat()));
        assert_eq!(status(&emu), None, "working, then alt exit");
    }

    /// While a frame is open, a record waits for vte; it takes effect when the
    /// frame lands, by its end sequence or by `finish_output`.
    #[test]
    fn osc7501_record_in_an_open_frame_waits_for_the_landing() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&[b"\x1b[?2026h" as &[u8], WORKING].concat());
        assert_eq!(status(&emu), None, "held with the frame");
        emu.finish_output();
        assert_eq!(status(&emu), Some(State::Working));
    }

    /// A child's own `ESC]52;f;…` applies nothing and leaves a genuine
    /// in-flight record intact; real clipboard stores still work.
    #[test]
    fn osc7501_forged_marker_is_ignored() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(b"\x1b]52;f;0\x07\x1b]52;f;99\x07");
        assert_eq!(status(&emu), None);
        emu.process(
            &[
                b"\x1b[?2026h" as &[u8],
                WORKING,
                b"\x1b]52;f;7\x07\x1b[?2026l",
            ]
            .concat(),
        );
        assert_eq!(status(&emu), Some(State::Working));
        emu.process(b"\x1b]52;c;aGk=\x07");
        assert_eq!(emu.drain_clipboard().stores.len(), 1);
    }

    /// An alt session that ended without `clear` leaves an expired main
    /// status; it must not hide the next agent's startup dialog.
    #[test]
    fn osc7501_expired_main_does_not_hide_startup_dialogs() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.process(&[b"\x1b[?1049h" as &[u8], IDLE, b"\x1b[?1049l"].concat());
        assert_eq!(status(&emu), None, "premise: the main status expired");
        emu.process(&[b"\x1b[?1049h" as &[u8], TRUST].concat());
        assert_eq!(status(&emu), Some(State::Blocked(Some(Kind::Permission))));
        emu.process(b"\x1b]7501;state=idle:app=codex\x1b\\");
        assert_eq!(status(&emu), Some(State::Idle), "the new main replaces it");
    }
}
