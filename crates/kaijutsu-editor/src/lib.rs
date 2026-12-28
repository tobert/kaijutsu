//! `EditorCore` — a pure vi editing engine.
//!
//! No UI toolkit, no kernel, no RPC. One editor's session-local state (buffer, cursor,
//! mode) driven by modalkit's `VimMachine` over modalkit's own `EditBuffer`, so
//! we inherit real vim semantics (motions, operators, registers) instead of
//! reimplementing a subset. The seam everything else is tested against:
//!
//! - [`EditorCore::apply_keys`] feeds a key sequence and returns the
//!   `(char_offset, insert, delete)` [`EditOp`]s those keystrokes produced —
//!   char-indexed to match the kernel's block text addressing.
//! - state accessors ([`EditorCore::text`], [`cursor`](EditorCore::cursor),
//!   [`mode`](EditorCore::mode)) are what a renderer draws and a test asserts.
//!
//! The kernel binds this to a kernel block: load block text in, mirror the
//! returned [`EditOp`]s onto the block, and feed peer ops back.

use editor_types::application::EmptyInfo;
use editor_types::context::{EditContext, Resolve};
use editor_types::prelude::{
    CloseFlags, EditTarget, MoveDir1D, MoveDir2D, MoveType, NumberChange, RangeType, RepeatType, ScrollSize,
    ScrollStyle, SearchType, TargetShape, ViewportContext,
};
use editor_types::{
    Action, CommandBarAction, CursorAction, EditAction, EditorAction, PromptAction, WindowAction,
};

use modalkit::actions::Editable;
use modalkit::editing::buffer::{CursorGroupId, EditBuffer};
use modalkit::editing::cursor::{Cursor, CursorGroup, CursorState};
use modalkit::editing::rope::EditRope;
use modalkit::editing::store::{RegisterCell, RegisterPutFlags, RegisterStore, Store};
use modalkit::prelude::Register;
use modalkit::env::vim::keybindings::{VimBindings, VimMachine};
use modalkit::env::vim::VimState;
use modalkit::key::TerminalKey;
use modalkit::keybindings::{BindingMachine, InputBindings, InputState};

use std::collections::VecDeque;
use std::ops::Range;

pub use kaijutsu_types::editor::{
    EditorSelection, RegisterShape, RegisterText, RegisterWrite, RegisterWriteKind, SelectionShape,
    UNNAMED_REGISTER,
};

use modalkit::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// One contiguous text edit, char-indexed (the kernel's block addressing): at `offset`,
/// remove `delete` chars and insert `insert`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditOp {
    /// Char offset into the buffer where the edit applies.
    pub offset: usize,
    /// Text inserted (empty for a pure delete).
    pub insert: String,
    /// Number of chars removed (0 for a pure insert).
    pub delete: usize,
}

/// A `ZZ`/`ZQ` close request modalkit surfaced during [`EditorCore::apply_keys`].
///
/// modalkit's vim bindings map `ZZ` → `WindowAction::Close(_, CloseFlags::WQ)`
/// (write + quit) and `ZQ` → `CloseFlags::FQ` (force quit). We have no window
/// system, so rather than execute the close we record the *intent* and let the
/// kernel act on it (checkpoint+drop vs discard+drop) — modalkit, which owns the
/// real mode state, is the only place that can tell `ZZ` from an inserted `ZZ`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseRequest {
    /// `ZZ` — checkpoint (flush) then quit.
    Write,
    /// `ZQ` — discard changes since the last checkpoint, then quit.
    Discard,
}

/// An ex-command (`:`-line) intent the editor surfaced — the command-mode
/// sibling of [`CloseRequest`].
///
/// `kaijutsu-editor` is pure (no kernel, no RPC), so it parses the typed `:`
/// command into *intents* and lets the kernel act on them (`Write` → checkpoint,
/// `Quit` → drop/rollback) — exactly the [`take_close`](EditorCore::take_close)
/// pattern, now for the command line. The kernel consumes a batch via
/// [`take_commands`](EditorCore::take_commands).
///
/// Dialect: `:w :q :wq :q! :x :w!` and argument-list verbs (`:n`, `:N`, `:first`, `:last`).
/// Substitute is handled separately and do not surface here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandRequest {
    /// `:w` / `:w!` — checkpoint (save) the buffer; stay open. `force` (`!`)
    /// overrides the kernel's load-generation check when the file changed on
    /// disk since open (vim's W12).
    Write { force: bool },
    /// `:q` / `:q!` — quit. `force` (`!`) discards changes since the last
    /// checkpoint; without it a *dirty* buffer must refuse (vim's "No write
    /// since last change"), which is the kernel's call to make.
    Quit { force: bool },
    /// `:n`, `:N`, `:first`, `:last`, or the kernel's own join — move to another file of the
    /// session's argument list. Without `force` (`!`) the kernel refuses to
    /// leave a buffer that differs from its checkpoint; with it, the buffer
    /// stays dirty and hidden. Always the last request of its line.
    Go { to: ArgMove, force: bool },
    /// `:args` — show the argument list on the status line.
    Args,
}

/// Where a [`CommandRequest::Go`] moves in the argument list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgMove {
    /// `:n` / `:Nn` — this many files forward.
    Next(usize),
    /// `:N` / `:prev` — this many files back.
    Prev(usize),
    /// `:first` / `:rew`.
    First,
    /// `:last`.
    Last,
    /// The file at `path` (the kernel's join; there is no `:e`), appended to the list when it is not
    /// already in it.
    Edit(String),
}

/// Keys a batch did not feed because an intent for the kernel stopped it (see
/// [`EditorCore::apply_keys`]). The kernel acts on the intent, then feeds them
/// to the current buffer's core with [`EditorCore::apply_pending`]; after a
/// move, that is the buffer the move landed on.
#[derive(Debug)]
pub struct PendingKeys(Vec<TerminalKey>);

/// vi's registers, moved from one [`EditorCore`] to the next so a yank or
/// delete outlives the editor it was made in: the unnamed register, `"0`,
/// the numbered delete ring `"1`–`"9`, the small delete `"-`, the named
/// registers `"a`–`"z`, and the last `:` line and search pattern.
///
/// Only the registers move. The rest of modalkit's store belongs to one
/// buffer: marks are keyed by a buffer id that every `EditorCore` shares, so
/// a moved store would carry one draft's marks into another's text.
/// Cursors, undo history, the mode and an open `:` line stay with the core.
#[derive(Default)]
pub struct Registers(RegisterStore);

/// The registers a [`Registers`] table row may name, in the order a listing
/// shows them: everything but the unnamed register, which a store derives
/// from the latest put.
const STORED_REGISTERS: &str = "0123456789-abcdefghijklmnopqrstuvwxyz";

impl Registers {
    /// Apply a write another editor made, through the same put that editor
    /// used: a yank sets the unnamed register and `"0`; a delete sets the
    /// unnamed register and pushes the delete ring, or sets `"-` for text
    /// without a line break; a named write sets that register (`a`–`z`,
    /// `1`–`9` without shifting the ring, or `-`) and the unnamed one. A write [`RegisterWrite::check`] refuses changes nothing.
    pub fn apply(&mut self, write: &RegisterWrite) -> Result<(), String> {
        write.check()?;
        let (reg, flags) = match write.kind {
            RegisterWriteKind::Yank => (Register::Unnamed, RegisterPutFlags::NONE),
            RegisterWriteKind::Delete => (Register::Unnamed, RegisterPutFlags::DELETE),
            RegisterWriteKind::Named(c) => (
                stored_register(c).ok_or_else(|| format!("register write names {c:?}, which is not a register"))?,
                RegisterPutFlags::NONE,
            ),
        };
        self.0
            .put(&reg, cell_of(&write.text, write.shape), flags)
            .map_err(|e| format!("register write refused: {e}"))
    }

    /// The registers besides the unnamed one that `write` sets when applied:
    /// `"0` for a yank, `"1`–`"9` for a delete with a line break and `"-`
    /// for one without, the named register for a named write.
    pub fn targets(write: &RegisterWrite) -> Vec<char> {
        match write.kind {
            RegisterWriteKind::Yank => vec!['0'],
            RegisterWriteKind::Delete if EditRope::from(write.text.as_str()).get_lines() >= 1 => {
                ('1'..='9').collect()
            }
            RegisterWriteKind::Delete => vec!['-'],
            RegisterWriteKind::Named(c) => vec![c],
        }
    }

    /// One text register's content; `None` when it is empty or `name` is
    /// not a text register.
    pub fn cell(&self, name: char) -> Option<RegisterText> {
        let reg = if name == UNNAMED_REGISTER { Register::Unnamed } else { stored_register(name)? };
        let cell = self.0.get(&reg).ok()?;
        let text = cell.value.to_string();
        (!text.is_empty()).then(|| RegisterText { name, text, shape: shape_of(cell.shape) })
    }

    /// Every text register that holds text: the unnamed register, `"0`,
    /// `"1`–`"9`, `"-`, then `"a`–`"z`.
    pub fn text_cells(&self) -> Vec<RegisterText> {
        std::iter::once(UNNAMED_REGISTER)
            .chain(STORED_REGISTERS.chars())
            .filter_map(|name| self.cell(name))
            .collect()
    }

    /// Rebuild text registers from stored rows, `(sequence number, cell)`.
    /// Each row goes through its own register's put in sequence order, so
    /// the unnamed register ends equal to the latest row. Within one
    /// sequence number (a delete that shifted the ring) `"1` goes last.
    /// A row naming the unnamed register or a register that is not a text
    /// register is refused.
    pub fn from_rows(rows: impl IntoIterator<Item = (u64, RegisterText)>) -> Result<Self, String> {
        let mut rows: Vec<(u64, RegisterText)> = rows.into_iter().collect();
        if let Some((_, bad)) = rows.iter().find(|(_, r)| stored_register(r.name).is_none()) {
            return Err(format!("a stored register row names {:?}, which is not one of {STORED_REGISTERS}", bad.name));
        }
        rows.sort_by_key(|(seq, r)| (*seq, r.name == '1'));
        let mut store = RegisterStore::default();
        for (_, row) in rows {
            let reg = stored_register(row.name).expect("checked above");
            store
                .put(&reg, cell_of(&row.text, row.shape), RegisterPutFlags::NONE)
                .map_err(|e| format!("register {:?} refused its row: {e}", row.name))?;
        }
        Ok(Registers(store))
    }

    /// Replace every text register with the snapshot's cell, and empty the
    /// ones the snapshot does not name. The last `:` line and the last search
    /// pattern stay. A name that is not a text register, or one named twice,
    /// is refused before anything changes.
    pub fn replace_text(&mut self, cells: &[RegisterText]) -> Result<(), String> {
        for (i, c) in cells.iter().enumerate() {
            if !kaijutsu_types::editor::is_text_register(c.name) {
                return Err(format!("{:?} is not a text register", c.name));
            }
            if cells[..i].iter().any(|d| d.name == c.name) {
                return Err(format!("register {:?} is named twice", c.name));
            }
        }
        let cell_for = |name: char| {
            cells
                .iter()
                .find(|c| c.name == name)
                .map(|c| cell_of(&c.text, c.shape))
                .unwrap_or_default()
        };
        for name in STORED_REGISTERS.chars() {
            let reg = stored_register(name).expect("a stored register");
            self.0
                .put(&reg, cell_for(name), RegisterPutFlags::NOTEXT)
                .map_err(|e| format!("register {name:?} refused: {e}"))?;
        }
        // The unnamed register alone: modalkit's put of a read-only register
        // stores nothing there and sets the unnamed register to the cell.
        self.0
            .put(&Register::LastInserted, cell_for(UNNAMED_REGISTER), RegisterPutFlags::NONE)
            .map_err(|e| format!("the unnamed register refused: {e}"))
    }
}

/// The modalkit register a stored row names: every text register but the
/// unnamed one.
fn stored_register(name: char) -> Option<Register> {
    match name {
        '0' => Some(Register::LastYanked),
        '1'..='9' => Some(Register::RecentlyDeleted(name as usize - '1' as usize)),
        '-' => Some(Register::SmallDelete),
        'a'..='z' => Some(Register::Named(name)),
        _ => None,
    }
}

fn shape_of(shape: TargetShape) -> RegisterShape {
    match shape {
        TargetShape::CharWise => RegisterShape::Charwise,
        TargetShape::LineWise => RegisterShape::Linewise,
        TargetShape::BlockWise => RegisterShape::Blockwise,
    }
}

fn cell_of(text: &str, shape: RegisterShape) -> RegisterCell {
    let shape = match shape {
        RegisterShape::Charwise => TargetShape::CharWise,
        RegisterShape::Linewise => TargetShape::LineWise,
        RegisterShape::Blockwise => TargetShape::BlockWise,
    };
    RegisterCell::new(shape, EditRope::from(text))
}

/// Whether a put into `register` leaves its text nowhere but the unnamed
/// register: neither a text register nor the black hole.
fn keeps_no_text(register: &Register) -> bool {
    !matches!(
        register,
        Register::Unnamed
            | Register::Named(_)
            | Register::LastYanked
            | Register::RecentlyDeleted(_)
            | Register::SmallDelete
            | Register::Blackhole
    )
}

/// A store's text registers at one moment, compared across a key to learn
/// the write the key made.
#[derive(PartialEq)]
struct TextRegisters {
    unnamed: RegisterCell,
    yanked: RegisterCell,
    ring: Vec<RegisterCell>,
    small: RegisterCell,
    named: Vec<RegisterCell>,
}

impl TextRegisters {
    fn of(store: &RegisterStore) -> Self {
        let get = |reg: Register| store.get(&reg).expect("a text register always reads");
        TextRegisters {
            unnamed: get(Register::Unnamed),
            yanked: get(Register::LastYanked),
            ring: (0..9).map(|i| get(Register::RecentlyDeleted(i))).collect(),
            small: get(Register::SmallDelete),
            named: ('a'..='z').map(|c| get(Register::Named(c))).collect(),
        }
    }

    /// The write that took `before` to `self`. `register` is the one the
    /// key named, if it named one: a put by name is a write to it. Otherwise
    /// the registers are compared, in this order: a
    /// named register changed to the unnamed register's text is a named
    /// write; `"0` changed to it is a yank; the ring or `"-` changed to it is
    /// a delete; the unnamed register changed to `"0`'s text is a yank, and
    /// to any other text a delete.
    fn write_since(&self, before: &TextRegisters, register: Option<&Register>) -> Option<RegisterWrite> {
        if let Some(write) = register.and_then(|r| self.write_by_name(before, r)) {
            return Some(write);
        }
        let write = |kind, cell: &RegisterCell| {
            Some(RegisterWrite { kind, text: cell.value.to_string(), shape: shape_of(cell.shape) })
        };
        let named = self
            .named
            .iter()
            .zip(&before.named)
            .zip('a'..='z')
            .find(|((now, was), _)| now != was && **now == self.unnamed);
        if let Some(((cell, _), name)) = named {
            return write(RegisterWriteKind::Named(name), cell);
        }
        if self.yanked != before.yanked && self.yanked == self.unnamed {
            return write(RegisterWriteKind::Yank, &self.yanked);
        }
        let ring_pushed = self.ring != before.ring && self.ring[0] == self.unnamed;
        let small_set = self.small != before.small && self.small == self.unnamed;
        if ring_pushed || small_set {
            return write(RegisterWriteKind::Delete, &self.unnamed);
        }
        if self.unnamed != before.unnamed {
            let kind = if self.unnamed == self.yanked { RegisterWriteKind::Yank } else { RegisterWriteKind::Delete };
            return write(kind, &self.unnamed);
        }
        None
    }
}

impl TextRegisters {
    /// The by-name write to `register`, when that is what took `before` to
    /// `self`: the register and the unnamed one hold the same text and no
    /// other register changed. Comparing registers alone cannot tell this
    /// from a delete or a yank, or see it when the register held the text.
    fn write_by_name(&self, before: &TextRegisters, register: &Register) -> Option<RegisterWrite> {
        let (name, now, was) = match *register {
            Register::Named(c @ 'a'..='z') => {
                let i = c as usize - 'a' as usize;
                (c, &self.named[i], &before.named[i])
            }
            Register::RecentlyDeleted(i @ 0..=8) => (char::from(b'1' + i as u8), &self.ring[i], &before.ring[i]),
            // A small delete puts text without a line break in `"-` too, and
            // replaying it as a delete does the same.
            Register::SmallDelete if self.small.value.get_lines() >= 1 => ('-', &self.small, &before.small),
            _ => return None,
        };
        let ring_kept = (0..9).all(|i| *register == Register::RecentlyDeleted(i) || self.ring[i] == before.ring[i]);
        let put = (now != was || self.unnamed != before.unnamed)
            && *now == self.unnamed
            && ring_kept
            && self.yanked == before.yanked
            && (name == '-' || self.small == before.small);
        put.then(|| RegisterWrite {
            kind: RegisterWriteKind::Named(name),
            text: now.value.to_string(),
            shape: shape_of(now.shape),
        })
    }
}

/// Text yanked: what the unnamed register holds after a `y`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yank {
    pub text: String,
    /// Whole lines, which `p` puts on their own lines below the cursor.
    /// Linewise text ends in a newline.
    pub linewise: bool,
}

impl Yank {
    /// Whole lines: `text` gains the closing newline linewise text carries.
    pub fn lines(text: &str) -> Self {
        let mut text = text.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Yank { text, linewise: true }
    }
}

/// A pure vi editor over one text buffer.
pub struct EditorCore {
    machine: VimMachine<TerminalKey, EmptyInfo>,
    buffer: EditBuffer<EmptyInfo>,
    store: Store<EmptyInfo>,
    group: CursorGroupId,
    viewport: ViewportContext<Cursor>,
    /// True while modalkit's command-line / search bar (`:`, `/`, `?`) is
    /// focused. That bar is a *separate* buffer (`cmdline`); the document must
    /// not see its keystrokes. Set on `CommandBar(Focus)`, cleared when the
    /// prompt submits/aborts.
    cmdline_active: bool,
    /// The bar's prefix (`:` for ex-commands, `/`·`?` for search) — kept so the
    /// renderer can draw the full line (`:wq`) and so submit knows which dialect
    /// to parse.
    cmdline_prefix: String,
    /// The command-line text buffer modalkit's edit actions flow into while the
    /// bar is focused — a real `EditBuffer`, so backspace / cursor motion work
    /// like vim's `:`-line. Reset on each focus.
    cmdline: EditBuffer<EmptyInfo>,
    cmdline_group: CursorGroupId,
    /// The action modalkit focused the bar with, and the context it carried.
    /// For `/`·`?` it is the search motion (with any pending operator, as in
    /// `d/pat`), run against the document when the bar submits.
    cmdline_action: Option<(Action<EmptyInfo>, EditContext)>,
    /// The last change `.` replays: modalkit's tracked edit sequence, copied
    /// out of the machine before the `:`·`/`·`?` bar opens and on each `.`.
    /// The copy exists because leaving the bar makes modalkit record its
    /// return-to-normal cursor reset as a new edit sequence, which would
    /// make `.` after `/pat` or `:w` do nothing.
    last_change: Vec<(Action<EmptyInfo>, EditContext)>,
    /// A `ZZ`/`ZQ` close intent produced by the last `apply_keys`, awaiting the
    /// kernel to consume it via [`take_close`](EditorCore::take_close).
    pending_close: Option<CloseRequest>,
    /// The outcome of a `:`-line submitted during the last `apply_keys`, awaiting
    /// the kernel via [`take_commands`](EditorCore::take_commands). `None` if no
    /// command was submitted; `Some(Err)` for an unknown command (fail loud).
    pending_commands: Option<Result<Vec<CommandRequest>, String>>,
    /// A `:s` substitution submitted during the current `apply_keys`, applied to
    /// the document buffer right after the keystroke that submitted it — so the
    /// per-keystroke diff turns it into [`EditOp`]s the kernel mirrors (unlike
    /// `:w`/`:q`, substitute is an *edit*, not a session-lifecycle command).
    pending_substitution: Option<Substitution>,
    /// The keys an intent for the kernel left unfed, awaiting the kernel via
    /// [`take_rest`](EditorCore::take_rest).
    pending_rest: Option<PendingKeys>,
    /// The text-register writes keys and outside yanks made, oldest first,
    /// awaiting [`take_register_writes`](EditorCore::take_register_writes).
    register_writes: Vec<RegisterWrite>,
}

impl EditorCore {
    /// Open an editor on `text`, starting in normal mode.
    ///
    /// Uses plain vim bindings — notably *without* `submit_on_enter`, so Enter
    /// inserts a newline (an editor, not a compose box).
    pub fn new(text: &str) -> Self {
        let mut machine = VimMachine::<TerminalKey, EmptyInfo>::empty();
        VimBindings::default().setup(&mut machine);

        let mut buffer = EditBuffer::<EmptyInfo>::from_str(String::new(), text);
        let group = buffer.create_group();

        let mut cmdline = EditBuffer::<EmptyInfo>::from_str(String::new(), "");
        let cmdline_group = cmdline.create_group();

        EditorCore {
            machine,
            buffer,
            store: Store::default(),
            group,
            viewport: ViewportContext::default(),
            cmdline_active: false,
            cmdline_prefix: String::new(),
            cmdline,
            cmdline_group,
            cmdline_action: None,
            last_change: Vec::new(),
            pending_close: None,
            pending_commands: None,
            pending_substitution: None,
            pending_rest: None,
            register_writes: Vec::new(),
        }
    }

    /// Open an editor on `text`, as [`Self::new`], holding `registers`: a
    /// `p` here puts what was yanked or deleted in the editor they came from.
    pub fn with_registers(text: &str, registers: Registers) -> Self {
        let mut core = Self::new(text);
        core.give_registers(registers);
        core
    }

    /// Move this editor's registers out, leaving it empty ones.
    pub fn take_registers(&mut self) -> Registers {
        Registers(std::mem::take(&mut self.store.registers))
    }

    /// Replace this editor's registers with `registers`.
    pub fn give_registers(&mut self, registers: Registers) {
        self.store.registers = registers.0;
    }

    /// Yank `text` from outside this buffer into the unnamed register and
    /// `"0`, as a `y` here would: the next `p` puts it. A client's own copy
    /// surface (the terminal client's copy mode, the app's diff viewer) uses
    /// this so its yank and the editor's are one.
    pub fn yank(&mut self, yank: &Yank) {
        let shape = if yank.linewise { TargetShape::LineWise } else { TargetShape::CharWise };
        let cell = RegisterCell::new(shape, EditRope::from(yank.text.as_str()));
        let before = TextRegisters::of(&self.store.registers);
        self.store
            .registers
            .put(&Register::Unnamed, cell, RegisterPutFlags::NONE)
            .expect("the unnamed register accepts any text");
        self.record_register_write(&before, None);
    }

    /// Take the writes to the text registers made since the last take,
    /// oldest first: one per editor action that changed them (a key can run
    /// more than one), and one per [`yank`](Self::yank) that
    /// changed them. Another store that [`Registers::apply`]s them in order
    /// holds the same text registers.
    pub fn take_register_writes(&mut self) -> Vec<RegisterWrite> {
        std::mem::take(&mut self.register_writes)
    }

    /// Finish a yank or delete into a register the editor keeps no text for
    /// (`"+`, `"*`) as one naming no register: modalkit sets only the unnamed
    /// register, which no write can express to another store.
    fn keep_as_unregistered(&mut self, action: &EditAction, before: &TextRegisters) {
        let now = TextRegisters::of(&self.store.registers);
        let changed = now.unnamed != before.unnamed;
        let flags = match action {
            EditAction::Yank(..) if changed || now.yanked != now.unnamed => RegisterPutFlags::NONE,
            EditAction::Delete(..) if changed || (now.ring[0] != now.unnamed && now.small != now.unnamed) => {
                RegisterPutFlags::DELETE
            }
            _ => return,
        };
        self.store
            .registers
            .put(&Register::Unnamed, now.unnamed, flags)
            .expect("the unnamed register accepts any text");
    }

    fn record_register_write(&mut self, before: &TextRegisters, register: Option<&Register>) {
        if let Some(write) = TextRegisters::of(&self.store.registers).write_since(before, register) {
            self.register_writes.push(write);
        }
    }

    /// Put the unnamed register, for a key that is not vi's own (`Ctrl+A ]`).
    ///
    /// In normal mode this is `p`, and a half-typed command (a count, an
    /// operator, `r`, `f`, a register name) is dropped first so it cannot
    /// read the put as its argument. In visual mode it is `p` over the
    /// selection. In insert and replace mode the text is inserted at the
    /// cursor and the mode stays. An empty buffer takes the text as its
    /// whole content, so whole lines leave no blank line around them. While
    /// the `:`·`/`·`?` bar is open nothing happens.
    pub fn put(&mut self) -> Vec<EditOp> {
        if self.cmdline_active {
            return Vec::new();
        }
        let mut ops = Vec::new();
        let empty = self.text().is_empty();
        let inserting = self.mode().is_some_and(|m| m.contains("INSERT") || m.contains("REPLACE"));
        if !inserting {
            if self.mode().is_some() && !empty {
                return self.apply_keys("p");
            }
            ops.extend(self.apply_keys("<Esc>"));
            if !empty {
                ops.extend(self.apply_keys("p"));
                return ops;
            }
        }
        let Ok(cell) = self.store.registers.get(&Register::Unnamed) else {
            return ops;
        };
        let text = cell.value.to_string();
        ops.extend(match (empty, cell.shape) {
            (true, TargetShape::LineWise) => self.insert_at_cursor(text.strip_suffix('\n').unwrap_or(&text)),
            _ => self.insert_at_cursor(&text),
        });
        ops
    }

    /// Take any `ZZ`/`ZQ` close intent the most recent `apply_keys` produced.
    /// The kernel calls this after every key batch to learn whether the session
    /// should be saved/discarded and dropped.
    pub fn take_close(&mut self) -> Option<CloseRequest> {
        self.pending_close.take()
    }

    /// Take any `:`-line command batch the most recent `apply_keys` submitted.
    /// `None` if no command was entered; `Some(Ok(cmds))` for a parsed dialect
    /// (possibly empty, as for a bare `:`); `Some(Err(msg))` for a message the
    /// kernel shows on the status line: an unknown command (vim's "Not an
    /// editor command"), a bad `:s`, or a failed `/`·`?`·`n`·`N` search
    /// ("Pattern not found"). Consumed like [`take_close`](Self::take_close).
    pub fn take_commands(&mut self) -> Option<Result<Vec<CommandRequest>, String>> {
        self.pending_commands.take()
    }

    /// Take the keys the last batch left unfed because an intent for the
    /// kernel stopped it. `None` when the batch ran to its end. The kernel
    /// acts on the intent, then feeds them to the current buffer (the one a
    /// move landed on, or this one) with [`apply_pending`](Self::apply_pending).
    pub fn take_rest(&mut self) -> Option<PendingKeys> {
        self.pending_rest.take()
    }

    /// Insert `text` at the leader cursor, returning the char-indexed
    /// [`EditOp`]s for the kernel to mirror onto the kernel block. The cursor ends
    /// just past the inserted text. `set_text` resets undo (a bulk paste is
    /// disruptive anyway — same trade-off as `:s`).
    pub fn insert_at_cursor(&mut self, text: &str) -> Vec<EditOp> {
        let at = self.cursor();
        self.insert_at(text, at)
    }

    /// Insert `text` at a char offset (clamped), returning the EditOps to
    /// mirror. The leader moves to the end of the insertion.
    fn insert_at(&mut self, text: &str, offset: usize) -> Vec<EditOp> {
        if text.is_empty() {
            return Vec::new();
        }
        let before = self.text();
        let mut chars: Vec<char> = before.chars().collect();
        let at = offset.min(chars.len());
        let inserted: Vec<char> = text.chars().collect();
        let inserted_len = inserted.len();
        chars.splice(at..at, inserted);
        let after: String = chars.into_iter().collect();
        self.set_text(&after);
        let (line, col) = line_col(&after, at + inserted_len);
        self.buffer.set_leader(self.group, Cursor::new(line, col));
        diff_op(&before, &after).into_iter().collect()
    }

    /// The command line the renderer should draw, with its prefix — e.g.
    /// `Some(":wq")` while the user is typing an ex-command, `None` when the bar
    /// is unfocused. The kernel surfaces this on `EditorState` so a renderer can
    /// show the `:`-strip without tracking mode itself.
    pub fn command_line(&self) -> Option<String> {
        if self.cmdline_active {
            Some(format!(
                "{}{}",
                self.cmdline_prefix,
                strip_one_trailing_newline(&self.cmdline.get_text())
            ))
        } else {
            None
        }
    }

    /// The buffer text, with modalkit's guaranteed trailing newline normalized
    /// away so the observable content matches what was loaded.
    ///
    /// modalkit's `EditRope` is line-terminated — it always ends in `\n` — so a
    /// file `"hello"` becomes `"hello\n"` internally. We strip one trailing
    /// newline here, so this cannot distinguish `"hello"` from `"hello\n"`. The
    /// kernel binding owns terminator fidelity: it remembers the loaded
    /// terminator and re-applies it on save.
    pub fn text(&self) -> String {
        strip_one_trailing_newline(&self.buffer.get_text())
    }

    /// Replace the whole buffer, so that [`text`](Self::text) returns exactly
    /// `text`. modalkit adds its line terminator only to text that does not
    /// end in a newline, so text that does must bring the terminator too:
    /// without it, `text()` would strip a newline that is content. Resets
    /// undo.
    fn set_text(&mut self, text: &str) {
        self.buffer.set_text(format!("{text}\n"));
    }

    /// The leader cursor's char offset into the buffer.
    pub fn cursor(&mut self) -> usize {
        let cur = self.buffer.get_leader(self.group);
        usize::from(self.buffer.get().cursor_to_offset(&cur))
    }

    /// Place the leader cursor at 0-based `line` and `col`, clamped to the
    /// buffer: a line past the end goes to the last line, and a column past
    /// the end goes to the last column the current mode can rest on (one past
    /// the last character in insert and replace mode, the last character
    /// otherwise, 0 on an empty line). Edits nothing: no text change, undo
    /// entry or register write. In visual mode the anchor stays.
    pub fn set_cursor(&mut self, line: usize, col: usize) {
        let text = self.text();
        let last = text.split('\n').count().saturating_sub(1);
        let line = line.min(last);
        let width = text.split('\n').nth(line).map_or(0, |l| l.chars().count());
        let past_end = self
            .mode()
            .is_some_and(|m| m.contains("INSERT") || m.contains("REPLACE"));
        let max_col = if past_end { width } else { width.saturating_sub(1) };
        self.buffer.set_leader(self.group, Cursor::new(line, col.min(max_col)));
    }

    /// The leader's visual-mode selection as the char spans a renderer
    /// highlights; `None` outside visual mode. Read from modalkit's anchor and
    /// cursor, so it follows every motion modalkit knows. See
    /// [`EditorSelection`] for the span rules of each shape.
    pub fn selection(&mut self) -> Option<EditorSelection> {
        let (start, end, shape) = self.buffer.get_leader_selection(self.group)?;
        let shape = match shape {
            TargetShape::CharWise => SelectionShape::Charwise,
            TargetShape::LineWise => SelectionShape::Linewise,
            TargetShape::BlockWise => SelectionShape::Blockwise,
        };
        let spans = selection_spans(&self.text(), (start.y, start.x), (end.y, end.x), shape);
        Some(EditorSelection { shape, spans })
    }

    /// The vim mode banner (`None` in normal mode; `Some("-- INSERT --")` etc.).
    pub fn mode(&self) -> Option<String> {
        self.machine.show_mode()
    }

    /// Reconcile the buffer to `new_text` — the authoritative, already-merged
    /// kernel block content after a **peer's** edit landed on the bound block —
    /// and transform the leader cursor so it tracks the change. Returns whether
    /// the buffer actually changed; `false` when `new_text` already equals the
    /// buffer (e.g. this session's own mirrored write echoing back through the
    /// block flow — the caller relies on this to skip self-writes).
    ///
    /// Reconciles at the text level: the block is the merged truth, so a
    /// re-read is canonical, and the single-region [`diff_op`] drives a
    /// one-region cursor transform (before → shift by net delta; at/after →
    /// unchanged; straddling → end of replacement). `set_text` resets undo
    /// history.
    pub fn apply_remote_text(&mut self, new_text: &str) -> bool {
        let old = self.text();
        let Some(op) = diff_op(&old, new_text) else {
            return false; // identical — nothing to merge (self-write echo)
        };
        let new_len = new_text.chars().count();
        // A visual selection keeps covering the same text: its anchor moves
        // by the same rule as the cursor. modalkit hands the selection back
        // sorted, so the anchor is whichever end the cursor is not.
        let cursor_pos = self.buffer.get_leader(self.group);
        let anchor = self.buffer.get_leader_selection(self.group).map(|(start, end, shape)| {
            let anchor = if start == cursor_pos { end } else { start };
            let offset = usize::from(self.buffer.get().cursor_to_offset(&anchor));
            (transform_cursor(offset, &op).min(new_len), shape)
        });
        let new_cursor = transform_cursor(self.cursor(), &op).min(new_len);
        self.set_text(new_text);
        let (line, col) = line_col(new_text, new_cursor);
        let cursor = Cursor::new(line, col);
        match anchor {
            Some((anchor, shape)) => {
                let (aline, acol) = line_col(new_text, anchor);
                let leader = CursorState::Selection(cursor, Cursor::new(aline, acol), shape);
                self.buffer.set_group(self.group, CursorGroup::new(leader, Vec::new()));
            }
            None => self.buffer.set_leader(self.group, cursor),
        }
        true
    }

    /// Feed a key sequence in vim notation (`"ihello<Esc>"`, `"dw"`, `"<C-w>"`)
    /// and return the char-indexed [`EditOp`]s it produced — one per keystroke
    /// that changed the buffer (no-op keystrokes emit nothing).
    ///
    /// An intent for the kernel ends the batch: a submitted `:` line, a
    /// failed search, `ZZ` or `ZQ`. The keys after it are kept for
    /// [`take_rest`](Self::take_rest) rather than fed here, so the kernel acts
    /// on each line before the next is typed, and the keys after a move run
    /// in the buffer it lands on.
    pub fn apply_keys(&mut self, keys: &str) -> Vec<EditOp> {
        self.feed_batch(parse_keys(keys))
    }

    /// Feed keys a previous batch left unfed ([`take_rest`](Self::take_rest)),
    /// as one new batch with the same rules as [`apply_keys`](Self::apply_keys).
    pub fn apply_pending(&mut self, keys: PendingKeys) -> Vec<EditOp> {
        self.feed_batch(keys.0)
    }

    fn feed_batch(&mut self, keys: Vec<TerminalKey>) -> Vec<EditOp> {
        let mut ops = Vec::new();
        self.start_batch();
        let mut keys = keys.into_iter();
        while let Some(key) = keys.next() {
            ops.extend(self.feed_key(key));
            if self.has_intent() {
                let rest: Vec<TerminalKey> = keys.collect();
                if !rest.is_empty() {
                    self.pending_rest = Some(PendingKeys(rest));
                }
                break;
            }
        }
        ops
    }

    /// Whether the batch so far left an intent for the kernel: a `ZZ`/`ZQ`,
    /// a `:` line's commands or error, or a failed search. Each has
    /// one slot, so the batch stops here rather than let a later key
    /// overwrite it.
    fn has_intent(&self) -> bool {
        self.pending_close.is_some() || self.pending_commands.is_some()
    }

    /// Feed one already-decoded terminal key — the seam a crossterm client
    /// uses instead of [`apply_keys`](Self::apply_keys)'s vim-notation string
    /// (which spells a literal `<` as `<lt>`). `KeyEvent` here is
    /// `modalkit::crossterm::event::KeyEvent`, so a crossterm frontend passes
    /// its own event through unchanged.
    ///
    /// One key is one batch: the `ZZ`/`:`-line intents
    /// ([`take_close`](Self::take_close), [`take_commands`](Self::take_commands))
    /// reflect this key alone.
    pub fn apply_key_event(&mut self, key: KeyEvent) -> Vec<EditOp> {
        self.start_batch();
        self.feed_key(TerminalKey::from(key))
    }

    /// Drop the intents a prior key batch left behind. They were already
    /// consumed by the caller, or are irrelevant — the session is still open.
    fn start_batch(&mut self) {
        self.pending_close = None;
        self.pending_commands = None;
        self.pending_substitution = None;
        self.pending_rest = None;
    }

    /// One keystroke: feed the machine, drain the actions it produced, and
    /// diff the buffer into the [`EditOp`]s the caller mirrors.
    fn feed_key(&mut self, key: TerminalKey) -> Vec<EditOp> {
        let mut ops = Vec::new();
        // Diff against the normalized (terminator-stripped) view so emitted
        // offsets are char-indexed into the logical content, matching the
        // kernel block — not modalkit's trailing-newline'd rope.
        let before = strip_one_trailing_newline(&self.buffer.get_text());
        self.machine.input_key(key);
        // Actions taken out of the machine to read its edit sequence wait
        // here, ahead of anything the machine still holds.
        let mut queue: VecDeque<(Action<EmptyInfo>, EditContext)> = VecDeque::new();
        while let Some((action, ctx)) = queue.pop_front().or_else(|| self.machine.pop()) {
            match action {
                // `:`/`/`/`?` focus the command-line/search bar — a separate
                // `EditBuffer` (`cmdline`). Reset it and remember the prefix
                // so subsequent keystrokes type into it, not the document.
                Action::CommandBar(CommandBarAction::Focus(prefix, _ct, act)) => {
                    self.cmdline_active = true;
                    self.cmdline_prefix = prefix;
                    self.cmdline = EditBuffer::<EmptyInfo>::from_str(String::new(), "");
                    self.cmdline_group = self.cmdline.create_group();
                    self.cmdline_action = Some((*act, ctx));
                    self.save_last_change(&mut queue, None);
                }
                Action::CommandBar(CommandBarAction::Unfocus) => {
                    self.cmdline_active = false;
                    self.cmdline_action = None;
                }
                // `<CR>` in a `/`·`?` bar stores the pattern as modalkit's
                // last search and runs the search motion on the document. An
                // empty pattern keeps the previous one, as in vim.
                Action::Prompt(PromptAction::Submit)
                    if self.cmdline_active && !self.cmdline_prefix.starts_with(':') =>
                {
                    self.cmdline_active = false;
                    let pattern = strip_one_trailing_newline(&self.cmdline.get_text());
                    let focused = self.cmdline_action.take();
                    if !pattern.is_empty() {
                        if let Err(e) = regex::Regex::new(&pattern) {
                            self.pending_commands = Some(Err(format!("invalid search pattern: {e}")));
                            continue;
                        }
                        self.store.registers.set_last_search(pattern.as_str());
                    }
                    if let Some((Action::Editor(ea), actx)) = focused {
                        self.edit_document(&ea, &actx);
                    }
                }
                // `<CR>` in a `:` bar submits: parse the typed line for its
                // dialect. Lifecycle verbs (`:w`/`:q`/…) queue intents the
                // kernel acts on; a `:s` queues a buffer edit applied below.
                Action::Prompt(PromptAction::Submit) if self.cmdline_active => {
                    self.cmdline_action = None;
                    let body = strip_one_trailing_newline(&self.cmdline.get_text());
                    match parse_ex_command(&body) {
                        Ok(ParsedLine::Commands(cmds)) => {
                            self.pending_commands = Some(Ok(cmds));
                        }
                        Ok(ParsedLine::Substitute(sub)) => {
                            self.pending_substitution = Some(sub);
                        }
                        Err(e) => self.pending_commands = Some(Err(e)),
                    }
                    self.cmdline_active = false;
                }
                // `<Esc>` / `<C-C>` (Abort) and any other prompt action close
                // the bar without running anything.
                Action::Prompt(_) if self.cmdline_active => {
                    self.cmdline_active = false;
                    self.cmdline_action = None;
                }
                // While the bar is focused, edits go to `cmdline` — real
                // command-line editing (insert, backspace, motion).
                Action::Editor(ea) if self.cmdline_active => {
                    let before = TextRegisters::of(&self.store.registers);
                    let ictx = (self.cmdline_group, &self.viewport, &ctx);
                    let _ = self.cmdline.editor_command(&ea, &ictx, &mut self.store);
                    self.record_register_write(&before, ctx.get_register().as_ref());
                }
                Action::Editor(EditorAction::Edit(spec, target)) if is_paragraph_target(&target) => {
                    match target {
                        EditTarget::Motion(MoveType::ParagraphBegin(dir), count)
                            if ctx.resolve(&spec) == EditAction::Motion =>
                        {
                            self.paragraph_cursor(dir, ctx.resolve(&count));
                        }
                        _ => {
                            self.refuse_paragraph_edit();
                            // The actions still to come belong to the refused command.
                            queue.clear();
                            while self.machine.pop().is_some() {}
                        }
                    }
                }
                Action::Editor(ea) => self.edit_document(&ea, &ctx),
                // `.` replays the last change through this loop, like typed
                // keys. The `.` context overrides the recorded count, and the
                // override sticks, so `3.` after `x` is `3x` and a later `.`
                // is `3x` again (modalkit's `VimState::merge`, as in vim).
                Action::Repeat(RepeatType::EditSequence) if !self.cmdline_active => {
                    self.save_last_change(&mut queue, Some(ctx));
                    for pair in self.last_change.iter().rev() {
                        queue.push_front(pair.clone());
                    }
                }
                // `ZZ`/`ZQ`: modalkit knows the real mode, so it only emits a
                // window-close here when the keys truly mean quit (an inserted
                // `ZZ` produces InsertText, not this). We have no windows —
                // record the intent for the kernel. `WQ` = write+quit (`ZZ`);
                // anything else here is force-quit (`ZQ` = `FQ`).
                Action::Window(WindowAction::Close(_, flags)) if !self.cmdline_active => {
                    self.pending_close = Some(if flags.contains(CloseFlags::WRITE) {
                        CloseRequest::Write
                    } else {
                        CloseRequest::Discard
                    });
                }
                // `<PageUp>`/`<PageDown>` (and `<C-b>`/`<C-f>`/`<C-u>`/`<C-d>`):
                // no window scrolls here, so the cursor moves by the same
                // number of lines.
                Action::Scroll(ScrollStyle::Direction2D(dir, size, _)) if !self.cmdline_active => {
                    self.scroll_cursor(dir, size, &ctx);
                }
                _ => {}
            }
        }
        // A submitted `:s` edits the document here, so the diff below turns
        // it into the EditOp(s) the kernel mirrors onto the kernel block.
        if let Some(sub) = self.pending_substitution.take() {
            self.apply_substitution(&sub);
        }
        let after = strip_one_trailing_newline(&self.buffer.get_text());
        if let Some(op) = diff_op(&before, &after) {
            ops.push(op);
        }
        ops
    }

    /// Move the cursor a page or half page up or down, keeping the column
    /// where the target line is long enough. Other scrolls do nothing: the
    /// editor has no window to scroll.
    fn scroll_cursor(&mut self, dir: MoveDir2D, size: ScrollSize, ctx: &EditContext) {
        let page = SCROLL_PAGE_LINES;
        let lines = match size {
            ScrollSize::Page => page,
            ScrollSize::HalfPage => page.div_ceil(2),
            _ => return,
        } * ctx.get_count().unwrap_or(1);
        let text = self.text();
        let last = text.split('\n').count().saturating_sub(1);
        let (line, col) = line_col(&text, self.cursor());
        let target = match dir {
            MoveDir2D::Down => line.saturating_add(lines).min(last),
            MoveDir2D::Up => line.saturating_sub(lines),
            _ => return,
        };
        let width = text.split('\n').nth(target).map_or(0, |l| l.chars().count());
        // Insert and replace may rest on the end of the line; other modes stop
        // on the last character.
        let past_end = self
            .mode()
            .is_some_and(|m| m.contains("INSERT") || m.contains("REPLACE"));
        let max_col = if past_end { width } else { width.saturating_sub(1) };
        self.buffer.set_leader(self.group, Cursor::new(target, col.min(max_col)));
    }

    /// vim's `{`/`}`, which modalkit 0.0.32 binds but does not implement.
    /// Only the cursor moves, so a visual selection follows it. A count that
    /// runs out of buffer leaves the cursor where it is.
    fn paragraph_cursor(&mut self, dir: MoveDir1D, count: usize) {
        let text = self.text();
        let (line, _) = line_col(&text, self.cursor());
        if let Some((line, col)) = paragraph_boundary(&text, line, dir, count) {
            self.buffer.set_leader(self.group, Cursor::new(line, col));
        }
    }

    /// Refuse an operator or text object over a paragraph, leaving text,
    /// registers and mode as they were.
    fn refuse_paragraph_edit(&mut self) {
        // `c` has already put the machine into insert mode.
        if self.mode().is_some_and(|m| m.contains("INSERT")) {
            self.machine.reset_mode();
        }
        // An older copy of the last change must not answer the next `.`.
        self.last_change.clear();
        self.pending_commands =
            Some(Err("Operators and text objects over paragraphs are not supported".to_string()));
    }

    /// Copy modalkit's current edit sequence into `last_change`, unless it is
    /// only the cursor reset modalkit records on leaving the `:`·`/`·`?` bar.
    /// `overrides` (the `.` context) is merged into the sequence and kept,
    /// in the machine and in the copy.
    ///
    /// `repeat` is the machine's only way to read the sequence: it puts the
    /// sequence at the front of the machine's action queue. The actions
    /// already queued move to `queue` first, so they keep their order and
    /// the sequence can be popped off cleanly.
    fn save_last_change(
        &mut self,
        queue: &mut VecDeque<(Action<EmptyInfo>, EditContext)>,
        overrides: Option<EditContext>,
    ) {
        while let Some(pair) = self.machine.pop() {
            queue.push_back(pair);
        }
        self.machine.repeat(RepeatType::EditSequence, overrides.clone());
        let mut sequence = Vec::new();
        while let Some(pair) = self.machine.pop() {
            sequence.push(pair);
        }
        let only_bar_exit = sequence.iter().all(|(a, _)| {
            matches!(a, Action::Editor(EditorAction::Cursor(CursorAction::Close(_))))
        });
        if !only_bar_exit {
            self.last_change = sequence;
        } else if let Some(overrides) = overrides {
            for (_, c) in self.last_change.iter_mut() {
                *c = VimState::<EmptyInfo>::merge(c.clone(), &overrides);
            }
        }
    }

    /// Run one editor action against the document buffer. A regex search
    /// (`/`·`?` submit, `n`, `N`, or an operator over one) first checks the
    /// last search pattern: without a pattern or a match it reports on the
    /// status line and leaves the cursor, because modalkit would treat an
    /// empty pattern as matching everywhere and report nothing on no match.
    fn edit_document(&mut self, ea: &EditorAction, ctx: &EditContext) {
        if let EditorAction::Edit(_, EditTarget::Search(SearchType::Regex, _, _)) = ea
            && let Err(msg) = self.check_last_search()
        {
            self.pending_commands = Some(Err(msg));
            return;
        }
        if let EditorAction::Edit(spec, _) = ea
            && let EditAction::ChangeNumber(change, _) = ctx.resolve(spec)
            && let Err(msg) = self.check_number_change(&change, ctx)
        {
            self.pending_commands = Some(Err(msg));
            return;
        }
        let before = TextRegisters::of(&self.store.registers);
        let ictx = (self.group, &self.viewport, ctx);
        // Editing errors (e.g. motion off the end) are non-fatal vim behavior,
        // not corruption — drop them, keep the buffer.
        let _ = self.buffer.editor_command(ea, &ictx, &mut self.store);
        let register = ctx.get_register();
        if let EditorAction::Edit(spec, _) = ea
            && register.as_ref().is_some_and(keeps_no_text)
        {
            self.keep_as_unregistered(&ctx.resolve(spec), &before);
        }
        self.record_register_write(&before, register.as_ref());
    }

    /// Check that the last search pattern exists, compiles, and matches
    /// somewhere in the document.
    fn check_last_search(&self) -> Result<(), String> {
        let pattern = self.store.registers.get_last_search().to_string();
        if pattern.is_empty() {
            return Err("No previous regular expression".to_string());
        }
        let regex = regex::Regex::new(&pattern).map_err(|e| format!("invalid search pattern: {e}"))?;
        if regex.is_match(&self.buffer.get_text()) {
            Ok(())
        } else {
            Err(format!("Pattern not found: {pattern}"))
        }
    }

    /// Check that `<C-a>`/`<C-x>` can change every number on the lines it
    /// touches. modalkit 0.0.32 loops forever on a number that does not
    /// parse as an `isize` and adds the count without an overflow check, so
    /// such a number refuses the whole change.
    ///
    /// The lines are the leader's line, or its selection's lines. A `g<C-a>`
    /// grows the step on each line, so the bound uses the count times the
    /// line count.
    fn check_number_change(&mut self, change: &NumberChange, ctx: &EditContext) -> Result<(), String> {
        let lines = match self.buffer.get_leader_selection(self.group) {
            Some((start, end, _)) => start.y..=end.y,
            None => {
                let y = self.buffer.get_leader(self.group).y;
                y..=y
            }
        };
        let count = match change {
            NumberChange::Increase(count) | NumberChange::Decrease(count) => ctx.resolve(count),
        };
        let step = isize::try_from(count.saturating_mul(lines.end() - lines.start() + 1))
            .unwrap_or(isize::MAX);
        let text = self.text();
        for line in text.lines().skip(*lines.start()).take(lines.end() - lines.start() + 1) {
            for number in decimal_numbers(line) {
                let fits = number
                    .parse::<isize>()
                    .is_ok_and(|n| n.checked_add(step).is_some() && n.checked_sub(step).is_some());
                if !fits {
                    return Err(format!("number too large to change: {number}"));
                }
            }
        }
        Ok(())
    }

    /// Run a parsed `:s` substitution against the document buffer and move the
    /// leader cursor onto the result (clamped). A no-match substitution leaves
    /// the buffer untouched. `set_text` resets undo.
    fn apply_substitution(&mut self, sub: &Substitution) {
        let text = self.text();
        let cursor = self.cursor();
        let cursor_line = line_col(&text, cursor).0;
        let new = sub.apply(&text, cursor_line);
        if new == text {
            return; // no match — nothing changed
        }
        let new_cursor = cursor.min(new.chars().count());
        self.set_text(&new);
        let (line, col) = line_col(&new, new_cursor);
        self.buffer.set_leader(self.group, Cursor::new(line, col));
    }
}

/// The decimal numbers in `line` as modalkit's `WordStyle::Number` finds
/// them: a run of ASCII digits, with a `-` directly before it.
fn decimal_numbers(line: &str) -> impl Iterator<Item = &str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() && !bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == bytes.len() {
            return None;
        }
        let start = if i > 0 && bytes[i - 1] == b'-' { i - 1 } else { i };
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        Some(&line[start..i])
    })
}

/// Remove at most one trailing `\n` (modalkit's guaranteed line terminator).
fn strip_one_trailing_newline(s: &str) -> String {
    s.strip_suffix('\n').unwrap_or(s).to_string()
}

/// What a submitted `:`-line parsed into. Lifecycle verbs ([`CommandRequest`])
/// are handed to the kernel; a [`Substitution`] is applied to the buffer here.
enum ParsedLine {
    Commands(Vec<CommandRequest>),
    Substitute(Substitution),
}

/// Parse the ex-command dialect. Substitute (`[range]s/pat/rep/flags`) is
/// recognized first (it isn't a bare verb); then the lifecycle verbs `w q wq x
/// exit` with an optional trailing `!` (force). A bare line is a no-op; an
/// unknown verb is a fail-loud error the kernel surfaces.
fn parse_ex_command(body: &str) -> Result<ParsedLine, String> {
    use CommandRequest::{Go, Quit, Write};
    let body = body.trim();

    if let Some(sub) = parse_substitute(body)? {
        return Ok(ParsedLine::Substitute(sub));
    }

    // The line is `[count]verb[!] [argument]`. A `!` forces only when it is
    // adjacent to the verb (`:w!`, not `:w !`): in vim `:w !cmd` pipes to a
    // command, so a bare `:w !` here fails loud as an unknown command rather
    // than quietly forcing.
    let (head, arg) = match body.split_once(char::is_whitespace) {
        Some((head, arg)) => (head, arg.trim()),
        None => (body, ""),
    };
    let (verb, force) = match head.strip_suffix('!') {
        Some(v) => (v, true),
        None => (head, false),
    };
    let digits = verb.len() - verb.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (count, verb) = verb.split_at(digits);
    let count = match count {
        "" => None,
        n => match n.parse::<usize>() {
            Ok(0) => return Err("Positive count required".to_string()),
            Ok(n) => Some(n),
            Err(_) => return Err(format!("Not an editor command: :{body}")),
        },
    };
    let unknown = || Err(format!("Not an editor command: :{body}"));
    if !arg.is_empty() {
        return unknown();
    }
    let steps = count.unwrap_or(1);
    let cmds = match verb {
        "" if count.is_none() => Vec::new(),
        "n" | "next" => vec![Go { to: ArgMove::Next(steps), force }],
        "N" | "Next" | "prev" | "previous" => vec![Go { to: ArgMove::Prev(steps), force }],
        "wn" | "wnext" => vec![Write { force }, Go { to: ArgMove::Next(steps), force }],
        "wN" | "wNext" | "wp" | "wprevious" => {
            vec![Write { force }, Go { to: ArgMove::Prev(steps), force }]
        }
        _ if count.is_some() && is_countless_verb(verb) => {
            return Err("No range allowed".to_string());
        }
        "w" | "write" => vec![Write { force }],
        "q" | "quit" => vec![Quit { force }],
        "wq" => vec![Write { force }, Quit { force }],
        "x" | "xit" | "exit" => vec![Write { force }, Quit { force }],
        "first" | "fir" | "rew" | "rewind" => vec![Go { to: ArgMove::First, force }],
        "last" | "la" => vec![Go { to: ArgMove::Last, force }],
        "args" | "ar" if !force => vec![CommandRequest::Args],
        _ => return unknown(),
    };
    Ok(ParsedLine::Commands(cmds))
}

/// The verbs that take no count. A count on one is refused (vim's E481)
/// rather than ignored.
fn is_countless_verb(verb: &str) -> bool {
    matches!(
        verb,
        "w" | "write" | "q" | "quit" | "wq" | "x" | "xit" | "exit" | "first" | "fir" | "rew"
            | "rewind" | "last" | "la" | "args" | "ar"
    )
}

/// Which lines a `:s` touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubRange {
    /// No range prefix — the line the cursor is on.
    CurrentLine,
    /// `%` — the whole buffer.
    Whole,
    /// `N` or `N,M` — 1-indexed, inclusive (clamped to the buffer).
    Lines(usize, usize),
}

/// A parsed `:s` substitution: a compiled Rust regex applied over a line range,
/// first-match-per-line unless `global` (`g`), using Rust replacement syntax (`$1`).
#[derive(Debug)]
struct Substitution {
    regex: regex::Regex,
    replacement: String,
    range: SubRange,
    global: bool,
}

impl Substitution {
    /// Apply to `text`, where `cursor_line` (0-indexed) is the current line for
    /// a rangeless `:s`. Returns the new text (equal to `text` on no match).
    fn apply(&self, text: &str, cursor_line: usize) -> String {
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let last = lines.len().saturating_sub(1);
        let (start, end) = match self.range {
            SubRange::CurrentLine => (cursor_line.min(last), cursor_line.min(last)),
            SubRange::Whole => (0, last),
            // 1-indexed → 0-indexed, clamped; an inverted range touches nothing.
            SubRange::Lines(a, b) => (a.saturating_sub(1).min(last), b.saturating_sub(1).min(last)),
        };
        for line in lines.iter_mut().take(end + 1).skip(start) {
            *line = if self.global {
                self.regex.replace_all(line, self.replacement.as_str()).into_owned()
            } else {
                self.regex.replace(line, self.replacement.as_str()).into_owned()
            };
        }
        lines.join("\n")
    }
}

/// Recognize and parse a substitute line (`[range]s<delim>pat<delim>rep<delim>flags`).
/// Returns `Ok(None)` when `body` isn't a substitute (so the caller falls
/// through to the lifecycle verbs), `Ok(Some)` when it parses, and `Err` for a
/// malformed substitute (bad regex, unknown flag, empty pattern) — fail loud.
fn parse_substitute(body: &str) -> Result<Option<Substitution>, String> {
    let (range, rest) = split_range(body);
    let Some(after_s) = rest.strip_prefix('s') else {
        return Ok(None); // not `s...`
    };
    // `s` must be followed by a delimiter (a non-alphanumeric, non-space char);
    // otherwise this is `set`/`s`/etc., not our substitute.
    let delim = match after_s.chars().next() {
        Some(d) if !d.is_alphanumeric() && !d.is_whitespace() => d,
        _ => return Ok(None),
    };

    let (pat, rep, flags) = split_substitute(after_s, delim);
    if pat.is_empty() {
        return Err("empty :s pattern is not supported".to_string());
    }
    let mut global = false;
    let mut ignore_case = false;
    for f in flags.chars() {
        match f {
            'g' => global = true,
            'i' => ignore_case = true,
            other => return Err(format!("unsupported :s flag '{other}'")),
        }
    }
    let regex = regex::RegexBuilder::new(&pat)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| format!("invalid :s pattern: {e}"))?;
    Ok(Some(Substitution {
        regex,
        replacement: rep,
        range,
        global,
    }))
}

/// Split a leading line-range off a command body, returning the range and the
/// remainder. Supports `%` (whole), `N` / `N,M` (1-indexed); anything else is
/// [`SubRange::CurrentLine`] with the body untouched.
fn split_range(body: &str) -> (SubRange, &str) {
    if let Some(rest) = body.strip_prefix('%') {
        return (SubRange::Whole, rest);
    }
    let d1: String = body.chars().take_while(|c| c.is_ascii_digit()).collect();
    if d1.is_empty() {
        return (SubRange::CurrentLine, body);
    }
    let after1 = &body[d1.len()..];
    if let Some(rest2) = after1.strip_prefix(',') {
        let d2: String = rest2.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !d2.is_empty() {
            let n = d1.parse().unwrap_or(1);
            let m = d2.parse().unwrap_or(n);
            return (SubRange::Lines(n, m), &rest2[d2.len()..]);
        }
    }
    let n = d1.parse().unwrap_or(1);
    (SubRange::Lines(n, n), after1)
}

/// Split `<delim>pat<delim>rep<delim>flags` (the text from the first delimiter
/// onward) into `(pattern, replacement, flags)`. A `\` escapes the delimiter
/// (kept literal in the pattern); other `\x` escapes pass through to the regex.
/// A trailing delimiter / omitted sections are allowed (`s/a/b`, `s/a/b/`).
fn split_substitute(after_s: &str, delim: char) -> (String, String, String) {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    // Skip the opening delimiter.
    for c in after_s.chars().skip(1) {
        if escaped {
            if c == delim {
                cur.push(delim); // `\<delim>` → a literal delimiter in the field
            } else {
                cur.push('\\');
                cur.push(c); // keep `\x` for the regex engine (e.g. `\d`)
            }
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == delim {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\'); // a dangling trailing backslash
    }
    parts.push(cur);
    let pat = parts.first().cloned().unwrap_or_default();
    let rep = parts.get(1).cloned().unwrap_or_default();
    let flags = parts.get(2).cloned().unwrap_or_default();
    (pat, rep, flags)
}

/// Minimal common-prefix/suffix diff of two strings into a single char-indexed
/// [`EditOp`]. `None` when they are equal.
///
/// Exact for a single contiguous change (every keystroke). A **multi-site**
/// change — a global `:%s/…/…/g`, or a future macro — collapses to ONE op
/// spanning first-changed to last-changed: the replacement text is correct
/// (re-inserting the unchanged middle verbatim), but the op is as large as that
/// span, not the edits. Fine under the single-writer session lock (the block
/// ends up right); the caveats are journal size and that a *concurrent* peer
/// edit inside the spanned-but-unchanged region would be clobbered on mirror. A
/// true multi-op diff is the fix if/when concurrent same-block editing lands.
fn diff_op(before: &str, after: &str) -> Option<EditOp> {
    if before == after {
        return None;
    }
    let b: Vec<char> = before.chars().collect();
    let a: Vec<char> = after.chars().collect();

    let mut prefix = 0;
    while prefix < b.len() && prefix < a.len() && b[prefix] == a[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < b.len() - prefix && suffix < a.len() - prefix
        && b[b.len() - 1 - suffix] == a[a.len() - 1 - suffix]
    {
        suffix += 1;
    }
    Some(EditOp {
        offset: prefix,
        insert: a[prefix..a.len() - suffix].iter().collect(),
        delete: b.len() - prefix - suffix,
    })
}

/// Transform a char-offset cursor against a single [`EditOp`] applied to the
/// same buffer (used when a peer's edit merges in). The three cases mirror
/// standard operational-transform cursor adjustment:
/// - edit entirely **before** the cursor → shift by the net length change;
/// - edit at or **after** the cursor → cursor unaffected;
/// - edit **straddling** the cursor → land at the end of the inserted region.
fn transform_cursor(cursor: usize, op: &EditOp) -> usize {
    let insert_len = op.insert.chars().count();
    if op.offset + op.delete <= cursor {
        // `op.delete <= cursor` here, so the subtraction can't underflow.
        cursor - op.delete + insert_len
    } else if op.offset >= cursor {
        cursor
    } else {
        op.offset + insert_len
    }
}

/// The half-open char spans a selection covers in `text`, between the sorted
/// `(line, column)` ends `start` and `end` (both ends included, as in vim).
/// Every span is clamped to the text; see [`EditorSelection`].
#[allow(clippy::single_range_in_vec_init)] // a span list holding one `Range` is the intended value
fn selection_spans(
    text: &str,
    start: (usize, usize),
    end: (usize, usize),
    shape: SelectionShape,
) -> Vec<Range<usize>> {
    let total = text.chars().count();
    let mut line_starts = Vec::new();
    let mut line_lens = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        let len = line.chars().count();
        line_starts.push(at);
        line_lens.push(len);
        at += len + 1;
    }
    let last = line_starts.len() - 1;
    // Offset of `(line, col)`; a column past the line end lands on its break.
    let offset = |(line, col): (usize, usize)| {
        let line = line.min(last);
        (line_starts[line] + col.min(line_lens[line])).min(total)
    };
    match shape {
        SelectionShape::Charwise => {
            vec![offset(start)..(offset(end) + 1).min(total)]
        }
        SelectionShape::Linewise => {
            let last_line = end.0.min(last);
            vec![offset((start.0, 0))..(line_starts[last_line] + line_lens[last_line] + 1).min(total)]
        }
        SelectionShape::Blockwise => {
            let left = start.1.min(end.1);
            let right = start.1.max(end.1).saturating_add(1);
            (start.0.min(last)..=end.0.min(last))
                .filter(|&line| left < line_lens[line])
                .map(|line| line_starts[line] + left..line_starts[line] + right.min(line_lens[line]))
                .collect()
        }
    }
}

/// Lines in one page for `<PageUp>`/`<PageDown>` and the scroll keys. The core
/// has no window, so the viewport handed to modalkit stays zero-sized (`H`,
/// `M`, `L` and `z<CR>` see no window); only `scroll_cursor` uses this.
const SCROLL_PAGE_LINES: usize = 24;

/// Whether `target` is one that modalkit would resolve over paragraphs.
fn is_paragraph_target(target: &EditTarget) -> bool {
    matches!(
        target,
        EditTarget::Motion(MoveType::ParagraphBegin(_), _) | EditTarget::Range(RangeType::Paragraph, _, _)
    )
}

/// Where `count` of vim's `}` (`Next`) or `{` (`Previous`) goes from `line`,
/// as `(line, column)`; `None` if the buffer ends before the count does.
///
/// A paragraph boundary is an empty line; a line holding only whitespace is
/// not one. Each step leaves any empty lines it starts on and stops at the next
/// empty line, or at the first or last line of the buffer. vim's nroff macro
/// and form feed boundaries are not recognized.
fn paragraph_boundary(text: &str, mut line: usize, dir: MoveDir1D, count: usize) -> Option<(usize, usize)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    let edge = match dir {
        MoveDir1D::Next => last,
        MoveDir1D::Previous => 0,
    };
    for step in 1..=count {
        let mut in_paragraph = !lines[line].is_empty();
        while line != edge {
            line = match dir {
                MoveDir1D::Next => line + 1,
                MoveDir1D::Previous => line - 1,
            };
            if !lines[line].is_empty() {
                in_paragraph = true;
            } else if in_paragraph {
                break;
            }
        }
        if line == edge && step < count {
            return None;
        }
    }
    // Going down, the last line is entered at its last character.
    let col = match dir {
        MoveDir1D::Next if line == last => lines[line].chars().count().saturating_sub(1),
        _ => 0,
    };
    Some((line, col))
}

/// Convert a char offset into a `(line, column)` pair over `text` — the form
/// modalkit's [`Cursor::new`] wants. Clamps implicitly by stopping at the end.
fn line_col(text: &str, char_off: usize) -> (usize, usize) {
    let mut line = 0;
    let mut col = 0;
    for ch in text.chars().take(char_off) {
        if ch == '\n' {
            line += 1;
            col = 0;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Parse vim key notation into `TerminalKey`s. Literal chars map to themselves;
/// `<...>` is a named/chorded key (`<Esc>`, `<CR>`, `<BS>`, `<Tab>`, `<Space>`,
/// `<C-x>`, `<lt>` for a literal `<`, `<Left>`/`<Right>`/`<Up>`/`<Down>`,
/// `<Home>`/`<End>`, `<PageUp>`/`<PageDown>`, `<Del>`). A bare `<` always opens
/// a token that runs to the next `>`. An unknown token is skipped; an
/// unterminated one runs to the end of the input, so the rest of the batch is
/// dropped.
fn parse_keys(s: &str) -> Vec<TerminalKey> {
    let mut keys = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut token = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                token.push(tc);
            }
            if let Some(k) = named_key(&token) {
                keys.push(k);
            }
        } else {
            keys.push(plain_key(c));
        }
    }
    keys
}

fn plain_key(c: char) -> TerminalKey {
    TerminalKey::from(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

fn named_key(token: &str) -> Option<TerminalKey> {
    let (code, mods) = match token.to_ascii_lowercase().as_str() {
        "esc" => (KeyCode::Esc, KeyModifiers::NONE),
        "cr" | "enter" | "return" => (KeyCode::Enter, KeyModifiers::NONE),
        "bs" | "backspace" => (KeyCode::Backspace, KeyModifiers::NONE),
        "tab" => (KeyCode::Tab, KeyModifiers::NONE),
        "space" => (KeyCode::Char(' '), KeyModifiers::NONE),
        "lt" => (KeyCode::Char('<'), KeyModifiers::NONE),
        "left" => (KeyCode::Left, KeyModifiers::NONE),
        "right" => (KeyCode::Right, KeyModifiers::NONE),
        "up" => (KeyCode::Up, KeyModifiers::NONE),
        "down" => (KeyCode::Down, KeyModifiers::NONE),
        "home" => (KeyCode::Home, KeyModifiers::NONE),
        "end" => (KeyCode::End, KeyModifiers::NONE),
        "pageup" => (KeyCode::PageUp, KeyModifiers::NONE),
        "pagedown" => (KeyCode::PageDown, KeyModifiers::NONE),
        "del" | "delete" => (KeyCode::Delete, KeyModifiers::NONE),
        other => {
            // <C-x> control chord.
            let rest = other.strip_prefix("c-")?;
            let ch = rest.chars().next()?;
            (KeyCode::Char(ch), KeyModifiers::CONTROL)
        }
    };
    Some(TerminalKey::from(KeyEvent::new(code, mods)))
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)] // a span list holding one `Range` is the intended value
mod tests {
    use super::*;

    #[test]
    fn insert_text_at_start() {
        let mut ed = EditorCore::new("");
        let ops = ed.apply_keys("ihello<Esc>");
        assert_eq!(ed.text(), "hello");
        // One op per typed char.
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[0], EditOp { offset: 0, insert: "h".into(), delete: 0 });
        assert_eq!(ops[4], EditOp { offset: 4, insert: "o".into(), delete: 0 });
    }

    #[test]
    fn zz_records_write_close() {
        let mut ed = EditorCore::new("hello");
        assert_eq!(ed.take_close(), None, "no close before ZZ");
        ed.apply_keys("ZZ");
        assert_eq!(
            ed.take_close(),
            Some(CloseRequest::Write),
            "ZZ is write+quit"
        );
        // take_close consumes it.
        assert_eq!(ed.take_close(), None);
    }

    #[test]
    fn zq_records_discard_close() {
        let mut ed = EditorCore::new("hello");
        ed.apply_keys("ZQ");
        assert_eq!(
            ed.take_close(),
            Some(CloseRequest::Discard),
            "ZQ is force-quit (discard)"
        );
    }

    #[test]
    fn inserted_zz_is_text_not_close() {
        // A `ZZ` typed in insert mode must NOT be read as a quit — modalkit's
        // mode awareness is exactly why this lives in the core, not the app.
        let mut ed = EditorCore::new("");
        ed.apply_keys("iZZ");
        assert_eq!(ed.text(), "ZZ");
        assert_eq!(ed.take_close(), None, "insert-mode ZZ is literal text");
    }

    // ── Command mode (`:` ex-line) ───────────────────────────────────────────

    /// Drain a batch's command intents, asserting one was submitted and parsed.
    fn commands(ed: &mut EditorCore) -> Vec<CommandRequest> {
        ed.take_commands()
            .expect("a command was submitted")
            .expect("the command parsed")
    }

    #[test]
    fn wq_writes_then_quits() {
        let mut ed = EditorCore::new("hello");
        ed.apply_keys(":wq<CR>");
        assert_eq!(
            commands(&mut ed),
            vec![
                CommandRequest::Write { force: false },
                CommandRequest::Quit { force: false }
            ],
        );
        // The buffer is untouched — `:wq` is intent, the kernel does the I/O.
        assert_eq!(ed.text(), "hello");
    }

    #[test]
    fn x_is_write_then_quit() {
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":x<CR>");
        assert_eq!(
            commands(&mut ed),
            vec![
                CommandRequest::Write { force: false },
                CommandRequest::Quit { force: false }
            ],
        );
    }

    #[test]
    fn bare_write_stays_open() {
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":w<CR>");
        assert_eq!(commands(&mut ed), vec![CommandRequest::Write { force: false }]);
    }

    #[test]
    fn bang_forces_quit() {
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":q!<CR>");
        assert_eq!(commands(&mut ed), vec![CommandRequest::Quit { force: true }]);
    }

    #[test]
    fn force_write_quit() {
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":wq!<CR>");
        assert_eq!(
            commands(&mut ed),
            vec![
                CommandRequest::Write { force: true },
                CommandRequest::Quit { force: true }
            ],
        );
    }

    #[test]
    fn space_before_bang_is_not_a_silent_force() {
        // `:w!` forces; `:w !` (space-bang) must NOT silently force — it fails
        // loud as an unknown verb (vim's `:w !cmd` pipe isn't ours).
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":w!<CR>");
        assert_eq!(
            commands(&mut ed),
            vec![CommandRequest::Write { force: true }],
            ":w! is a forced write"
        );

        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":w !<CR>");
        assert!(
            ed.take_commands().expect("submit").is_err(),
            ":w ! is not a silent force-write"
        );
    }

    #[test]
    fn unknown_command_is_a_fail_loud_error() {
        let mut ed = EditorCore::new("hi");
        ed.apply_keys(":frobnicate<CR>");
        let outcome = ed.take_commands().expect("a command was submitted");
        assert!(outcome.is_err(), "an unknown verb must surface an error");
        // ...and it didn't touch the document.
        assert_eq!(ed.text(), "hi");
    }

    #[test]
    fn aborting_the_command_line_runs_nothing() {
        let mut ed = EditorCore::new("hello");
        ed.apply_keys(":wq<Esc>");
        assert_eq!(ed.take_commands(), None, "Esc aborts — no command submitted");
        assert_eq!(ed.text(), "hello");
        // Editing resumes after the bar closes.
        ed.apply_keys("x");
        assert_eq!(ed.text(), "ello");
    }

    #[test]
    fn command_line_text_is_visible_while_typing() {
        // The renderer draws `command_line()`; it tracks the typed line.
        let mut ed = EditorCore::new("hello");
        assert_eq!(ed.command_line(), None, "no bar in normal mode");
        ed.apply_keys(":w");
        assert_eq!(ed.command_line().as_deref(), Some(":w"));
        ed.apply_keys("q");
        assert_eq!(ed.command_line().as_deref(), Some(":wq"));
        // Submitting closes the bar.
        ed.apply_keys("<CR>");
        assert_eq!(ed.command_line(), None, "bar closes on submit");
    }

    #[test]
    fn backspace_edits_the_command_line() {
        // The cmdline is a real EditBuffer, so a typo is fixable.
        let mut ed = EditorCore::new("hello");
        ed.apply_keys(":wx<BS>q<CR>");
        assert_eq!(commands(&mut ed), vec![
            CommandRequest::Write { force: false },
            CommandRequest::Quit { force: false },
        ]);
    }

    // ── The argument list (`:n`, `:N`, `:first`, …) ─────────────────────────────

    fn go(to: ArgMove, force: bool) -> CommandRequest {
        CommandRequest::Go { to, force }
    }

    #[test]
    fn argument_list_verbs_parse_into_moves() {
        let cases: &[(&str, Vec<CommandRequest>)] = &[
            (":n<CR>", vec![go(ArgMove::Next(1), false)]),
            (":next<CR>", vec![go(ArgMove::Next(1), false)]),
            (":n!<CR>", vec![go(ArgMove::Next(1), true)]),
            (":2n<CR>", vec![go(ArgMove::Next(2), false)]),
            (":N<CR>", vec![go(ArgMove::Prev(1), false)]),
            (":Next<CR>", vec![go(ArgMove::Prev(1), false)]),
            (":prev<CR>", vec![go(ArgMove::Prev(1), false)]),
            (":previous!<CR>", vec![go(ArgMove::Prev(1), true)]),
            (":3N<CR>", vec![go(ArgMove::Prev(3), false)]),
            (":first<CR>", vec![go(ArgMove::First, false)]),
            (":rew<CR>", vec![go(ArgMove::First, false)]),
            (":rewind!<CR>", vec![go(ArgMove::First, true)]),
            (":last<CR>", vec![go(ArgMove::Last, false)]),
            (":la!<CR>", vec![go(ArgMove::Last, true)]),
            (":args<CR>", vec![CommandRequest::Args]),
            (
                ":wn<CR>",
                vec![CommandRequest::Write { force: false }, go(ArgMove::Next(1), false)],
            ),
            (
                ":2wn<CR>",
                vec![CommandRequest::Write { force: false }, go(ArgMove::Next(2), false)],
            ),
            (
                ":wN<CR>",
                vec![CommandRequest::Write { force: false }, go(ArgMove::Prev(1), false)],
            ),
        ];
        for (keys, want) in cases {
            let mut ed = EditorCore::new("hi");
            ed.apply_keys(keys);
            assert_eq!(&commands(&mut ed), want, "{keys}");
        }
    }

    #[test]
    fn argument_list_verbs_refuse_malformed_lines() {
        for (keys, want) in [
            (":0n<CR>", "Positive count required"),
            (":2w<CR>", "No range allowed"),
            (":2first<CR>", "No range allowed"),
            (":n foo<CR>", "Not an editor command"),
            (":args foo<CR>", "Not an editor command"),
        ] {
            let mut ed = EditorCore::new("hi");
            ed.apply_keys(keys);
            let err = ed.take_commands().expect("submitted").expect_err(keys);
            assert!(err.contains(want), "{keys}: {err}");
        }
    }

    /// A move leaves this buffer, so the keys after it belong to the next
    /// one: the batch stops at the move and hands the rest back.
    #[test]
    fn a_move_stops_the_batch_and_keeps_the_rest() {
        let mut ed = EditorCore::new("one\ntwo");
        ed.apply_keys(":n<CR>ddix<Esc>");
        assert_eq!(ed.text(), "one\ntwo", "keys after :n must not edit this buffer");
        assert_eq!(commands(&mut ed), vec![go(ArgMove::Next(1), false)]);
        let rest = ed.take_rest().expect("the keys after :n come back");

        let mut next = EditorCore::new("alpha\nbeta");
        next.apply_pending(rest);
        assert_eq!(next.text(), "xbeta", "the rest runs in the next buffer");
        assert!(next.take_rest().is_none());
    }

    /// Every submitted `:` line ends its batch, so one line's intent is never
    /// overwritten by the next: the rest comes back for the kernel to feed
    /// after it has acted on this line.
    #[test]
    fn every_colon_line_stops_the_batch() {
        let mut ed = EditorCore::new("one");
        ed.apply_keys(":w<CR>:n<CR>");
        assert_eq!(commands(&mut ed), vec![CommandRequest::Write { force: false }]);
        let rest = ed.take_rest().expect("the :n comes back");
        ed.apply_pending(rest);
        assert_eq!(commands(&mut ed), vec![go(ArgMove::Next(1), false)]);

        let mut ed = EditorCore::new("one");
        ed.apply_keys(":args<CR>x");
        assert_eq!(ed.text(), "one", "the x waits for the kernel");
        let rest = ed_rest(&mut ed);
        ed.apply_pending(rest);
        assert_eq!(ed.text(), "ne");
        assert!(ed.take_rest().is_none());
    }

    fn ed_rest(ed: &mut EditorCore) -> PendingKeys {
        ed.take_rest().expect("keys after the line come back")
    }

    #[test]
    fn typed_colon_in_insert_mode_is_text_not_command() {
        // A `:` in insert mode is literal — mode awareness lives in modalkit.
        let mut ed = EditorCore::new("");
        ed.apply_keys("ihttp://x<Esc>");
        assert_eq!(ed.text(), "http://x");
        assert_eq!(ed.take_commands(), None, "no command from an inserted colon");
    }

    // ── Substitute (`:s`) ────────────────────────────────────────────────────
    //
    // `:s` is an *edit*: it mutates the buffer and flows through the normal
    // diff→EditOp path. The dialect is Rust regex + Rust replacement syntax.
    // Extensive on purpose — this is the surface most likely to surprise.

    mod substitute {
        use super::*;

        /// `(initial, keys, expected_text)` — run a `:s` and assert the buffer.
        fn sub(initial: &str, keys: &str, expected: &str) {
            let mut ed = EditorCore::new(initial);
            ed.apply_keys(keys);
            assert_eq!(ed.text(), expected, "keys {keys:?} on {initial:?}");
        }

        #[test]
        fn current_line_first_match() {
            sub("foo foo", ":s/foo/bar/<CR>", "bar foo");
        }

        #[test]
        fn current_line_global() {
            sub("foo foo foo", ":s/foo/bar/g<CR>", "bar bar bar");
        }

        #[test]
        fn whole_buffer_global() {
            sub("a a\nb a", ":%s/a/X/g<CR>", "X X\nb X");
        }

        #[test]
        fn whole_buffer_first_per_line() {
            // No `g`: first match on EACH line in range (vim's per-line model).
            sub("a a\na a", ":%s/a/X/<CR>", "X a\nX a");
        }

        #[test]
        fn rangeless_touches_only_the_cursor_line() {
            let mut ed = EditorCore::new("x x\nx x\nx x");
            ed.apply_keys("j"); // cursor → line 1
            ed.apply_keys(":s/x/Y/g<CR>");
            assert_eq!(ed.text(), "x x\nY Y\nx x", "only the cursor's line changes");
        }

        #[test]
        fn numeric_line_range() {
            sub("x\nx\nx\nx", ":2,3s/x/Y/<CR>", "x\nY\nY\nx");
        }

        #[test]
        fn single_numbered_line() {
            sub("x\nx\nx", ":2s/x/Y/<CR>", "x\nY\nx");
        }

        #[test]
        fn regex_metacharacters() {
            sub("a1b22c", ":s/[0-9]+/#/g<CR>", "a#b#c");
        }

        #[test]
        fn capture_group_replacement() {
            // Rust replacement syntax: `$1`. `${1}` also works; bare `$1` here.
            sub("key=val", ":s/(\\w+)=(\\w+)/$2=$1/<CR>", "val=key");
        }

        #[test]
        fn case_insensitive_flag() {
            sub("HELLO hello", ":s/hello/hi/gi<CR>", "hi hi");
        }

        #[test]
        fn alternate_delimiter() {
            // vim allows any delimiter; useful when the pattern contains `/`.
            sub("a/b/c", ":s#/#_#g<CR>", "a_b_c");
        }

        #[test]
        fn escaped_delimiter_is_literal() {
            sub("a/b end", ":s/a\\/b/X/<CR>", "X end");
        }

        #[test]
        fn no_match_is_a_noop_and_emits_no_op() {
            let mut ed = EditorCore::new("hello");
            let ops = ed.apply_keys(":s/zzz/QQQ/<CR>");
            assert_eq!(ed.text(), "hello", "no match → buffer unchanged");
            assert!(ops.is_empty(), "no match → no EditOp to mirror");
        }

        #[test]
        fn a_real_substitution_emits_an_editop() {
            // The kernel mirrors these ops onto the kernel block — they must exist.
            let mut ed = EditorCore::new("foo");
            let ops = ed.apply_keys(":s/foo/barbaz/<CR>");
            assert_eq!(ed.text(), "barbaz");
            assert!(!ops.is_empty(), "a substitution must emit at least one EditOp");
        }

        #[test]
        fn invalid_regex_is_a_fail_loud_error() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys(":s/[/x/<CR>");
            let outcome = ed.take_commands().expect("submit happened");
            assert!(outcome.is_err(), "an unclosed class must error, not edit");
            assert_eq!(ed.text(), "hello", "the buffer is untouched on a bad pattern");
        }

        #[test]
        fn unsupported_flag_is_an_error() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys(":s/h/H/z<CR>");
            assert!(ed.take_commands().expect("submit").is_err());
            assert_eq!(ed.text(), "hello");
        }

        #[test]
        fn empty_pattern_is_an_error() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys(":s///<CR>");
            assert!(ed.take_commands().expect("submit").is_err());
        }

        #[test]
        fn bare_s_is_not_a_substitute() {
            // No delimiter → not a substitute; falls through to the verb match,
            // which doesn't know `s` → fail loud (repeat-last-:s is deferred).
            let mut ed = EditorCore::new("hello");
            ed.apply_keys(":s<CR>");
            let outcome = ed.take_commands().expect("submit");
            assert!(outcome.is_err(), "bare :s is an unknown command for now");
            assert_eq!(ed.text(), "hello");
        }

        #[test]
        fn set_is_not_mistaken_for_substitute() {
            // `:set` starts with `s` but `e` is not a delimiter.
            assert!(parse_substitute("set").unwrap().is_none());
        }

        #[test]
        fn cursor_clamps_after_a_shortening_substitution() {
            let mut ed = EditorCore::new("hello world");
            ed.apply_keys("$"); // cursor at end (offset 10)
            ed.apply_keys(":s/world/!/<CR>"); // "hello !" — much shorter
            assert_eq!(ed.text(), "hello !");
            assert!(ed.cursor() <= ed.text().chars().count(), "cursor stays in bounds");
        }

        // ── direct unit tests of the parse helpers ──

        #[test]
        fn split_range_variants() {
            assert_eq!(split_range("s/a/b/"), (SubRange::CurrentLine, "s/a/b/"));
            assert_eq!(split_range("%s/a/b/"), (SubRange::Whole, "s/a/b/"));
            assert_eq!(split_range("3s/a/b/"), (SubRange::Lines(3, 3), "s/a/b/"));
            assert_eq!(split_range("2,5s/a/b/"), (SubRange::Lines(2, 5), "s/a/b/"));
        }

        #[test]
        fn split_substitute_fields() {
            assert_eq!(
                split_substitute("/a/b/g", '/'),
                ("a".into(), "b".into(), "g".into())
            );
            // Omitted trailing sections.
            assert_eq!(
                split_substitute("/a/b", '/'),
                ("a".into(), "b".into(), String::new())
            );
            // Escaped delimiter folds into the pattern; `\w` passes through.
            assert_eq!(
                split_substitute("/a\\/\\w/b/", '/'),
                ("a/\\w".into(), "b".into(), String::new())
            );
        }
    }

    // ── Removed verbs — `:r`, `:r !cmd`, `:e` ────────────────────────────────
    //
    // The ex dialect reads no files and runs no commands. Pulling text in is
    // the Ctrl-Z shell's job, so these lines fail loud like any unknown verb.

    mod removed_verbs {
        use super::*;

        #[test]
        fn read_and_edit_lines_are_not_editor_commands() {
            for line in [
                ":r notes.txt",
                ":read notes.txt",
                ":r !date",
                ":r!date",
                ":read !ls -la",
                ":e other.md",
                ":edit /a/b.rs",
                ":e! b.rs",
                ":r",
                ":e",
            ] {
                let mut ed = EditorCore::new("hello");
                let ops = ed.apply_keys(&format!("{line}<CR>"));
                assert!(ops.is_empty(), "{line} must not edit");
                assert_eq!(ed.text(), "hello", "{line}");
                let err = ed
                    .take_commands()
                    .expect("a submitted line reports")
                    .expect_err(line);
                assert_eq!(err, format!("Not an editor command: {line}"), "{line}");
            }
        }
    }

    // ── Substitute ranges ────────────────────────────────────────────────────

    mod substitute_ranges {
        use super::*;

        #[test]
        fn whole_buffer_global_hits_every_match_on_every_line() {
            let mut ed = EditorCore::new("aa a\nxa\nb\naaa");
            ed.apply_keys(":%s/a/b/g<CR>");
            assert_eq!(ed.text(), "bb b\nxb\nb\nbbb");
        }

        #[test]
        fn line_range_touches_only_those_lines() {
            let mut ed = EditorCore::new("x1\nx2\nx3\nx4");
            ed.apply_keys(":2,3s/x/y/<CR>");
            assert_eq!(ed.text(), "x1\ny2\ny3\nx4");
        }
    }

    // ── Insertion — the pure half a paste (or an app input path) calls ────────

    mod insert {
        use super::*;

        #[test]
        fn insert_at_cursor_splices_and_emits_one_op() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys("ll"); // cursor at offset 2
            let ops = ed.insert_at_cursor("XYZ");
            assert_eq!(ed.text(), "heXYZllo");
            assert_eq!(ops, vec![EditOp { offset: 2, insert: "XYZ".into(), delete: 0 }]);
            assert_eq!(ed.cursor(), 5, "cursor lands just past the insertion");
        }

        #[test]
        fn insert_at_cursor_handles_multiline_content() {
            let mut ed = EditorCore::new("ab");
            ed.apply_keys("l"); // offset 1
            let ops = ed.insert_at_cursor("X\nY");
            assert_eq!(ed.text(), "aX\nYb");
            assert_eq!(ops, vec![EditOp { offset: 1, insert: "X\nY".into(), delete: 0 }]);
        }

        #[test]
        fn insert_empty_is_a_noop() {
            let mut ed = EditorCore::new("hello");
            assert!(ed.insert_at_cursor("").is_empty());
            assert_eq!(ed.text(), "hello");
        }

        #[test]
        fn insert_at_explicit_offset_ignores_the_live_cursor() {
            // The offset wins over the live cursor. Cursor at 0; insert at 2.
            let mut ed = EditorCore::new("hello");
            assert_eq!(ed.cursor(), 0, "live cursor still at start");
            let ops = ed.insert_at("XY", 2);
            assert_eq!(ed.text(), "heXYllo", "inserted at the captured offset, not the live cursor");
            assert_eq!(ops, vec![EditOp { offset: 2, insert: "XY".into(), delete: 0 }]);
            assert_eq!(ed.cursor(), 4, "cursor lands past the insertion");
        }

        #[test]
        fn insert_at_clamps_an_out_of_bounds_offset() {
            // An offset past the buffer clamps to the end, never panics.
            let mut ed = EditorCore::new("hi");
            let ops = ed.insert_at("!", 99);
            assert_eq!(ed.text(), "hi!", "clamped to the end");
            assert_eq!(ops, vec![EditOp { offset: 2, insert: "!".into(), delete: 0 }]);
        }
    }

    /// Text put into the buffer keeps every trailing newline, whichever way it
    /// got there. The op reported for an edit, applied to the text before it,
    /// always gives the text after it: a client mirrors only the op.
    mod trailing_newlines {
        use super::*;

        fn apply(text: &str, ops: &[EditOp]) -> String {
            let mut chars: Vec<char> = text.chars().collect();
            for op in ops {
                chars.splice(op.offset..op.offset + op.delete, op.insert.chars());
            }
            chars.into_iter().collect()
        }

        #[test]
        fn a_paste_at_the_end_keeps_its_newlines() {
            for start in ["", "a", "a\nb"] {
                for paste in ["X", "X\n", "X\n\n", "\n", "\n\n\n"] {
                    let mut ed = EditorCore::new(start);
                    let end = start.chars().count();
                    let ops = ed.insert_at(paste, end);
                    assert_eq!(ed.text(), format!("{start}{paste}"), "{paste:?} onto {start:?}");
                    assert_eq!(apply(start, &ops), ed.text(), "{paste:?} onto {start:?}: {ops:?}");
                    assert_eq!(ed.cursor(), end + paste.chars().count(), "{paste:?} onto {start:?}");
                }
            }
        }

        #[test]
        fn an_edit_elsewhere_keeps_the_newlines_at_the_end() {
            // The first of the final newlines is the terminator `new` sets aside.
            let mut ed = EditorCore::new("x\n\n\n");
            assert_eq!(ed.text(), "x\n\n");
            let ops = ed.insert_at_cursor("P");
            assert_eq!(ed.text(), "Px\n\n");
            assert_eq!(apply("x\n\n", &ops), "Px\n\n");
        }

        #[test]
        fn a_substitution_keeps_the_newlines_at_the_end() {
            let mut ed = EditorCore::new("x\n\n\n");
            let ops = ed.apply_keys(":%s/x/Y/<CR>");
            assert_eq!(ed.text(), "Y\n\n");
            assert_eq!(ops, vec![EditOp { offset: 0, insert: "Y".into(), delete: 1 }]);
        }

        #[test]
        fn remote_text_is_taken_exactly_and_its_echo_is_a_noop() {
            for text in ["a", "a\n", "a\n\n", "\n"] {
                let mut ed = EditorCore::new("start");
                assert!(ed.apply_remote_text(text));
                assert_eq!(ed.text(), text);
                assert!(!ed.apply_remote_text(text), "{text:?} came back as a change");
            }
        }
    }

    #[test]
    fn close_intent_resets_each_batch() {
        // A normal-mode batch with no quit clears a stale intent.
        let mut ed = EditorCore::new("hello");
        ed.apply_keys("ZQ");
        // Re-open conceptually: a fresh batch of ordinary keys clears the intent.
        ed.apply_keys("x");
        assert_eq!(ed.take_close(), None, "non-quit batch leaves no close intent");
    }

    #[test]
    fn x_deletes_char_under_cursor() {
        let mut ed = EditorCore::new("hello");
        let ops = ed.apply_keys("x");
        assert_eq!(ed.text(), "ello");
        assert_eq!(ops, vec![EditOp { offset: 0, insert: String::new(), delete: 1 }]);
    }

    #[test]
    fn dw_deletes_word() {
        let mut ed = EditorCore::new("hello world");
        ed.apply_keys("dw");
        assert_eq!(ed.text(), "world");
    }

    #[test]
    fn mode_tracks_insert_and_normal() {
        let mut ed = EditorCore::new("");
        assert_eq!(ed.mode(), None, "starts in normal mode");
        ed.apply_keys("i");
        assert_eq!(ed.mode().as_deref(), Some("-- INSERT --"));
        ed.apply_keys("<Esc>");
        assert_eq!(ed.mode(), None, "Esc returns to normal");
    }

    #[test]
    fn enter_inserts_newline_not_submit() {
        // The editor (unlike compose) must treat Enter as a newline.
        let mut ed = EditorCore::new("");
        ed.apply_keys("iab<CR>cd<Esc>");
        assert_eq!(ed.text(), "ab\ncd");
    }

    #[test]
    fn trailing_newline_is_normalized_away() {
        // modalkit's rope is line-terminated; observable content must not
        // grow a phantom newline (kernel binding preserves the loaded terminator).
        let ed = EditorCore::new("hello");
        assert_eq!(ed.text(), "hello");
    }

    /// Coverage map for the editing surface the e2e can drive end to end. Each
    /// case is real modalkit vim flowing through `apply_keys` → buffer; the
    /// *whole* `kj vi`/kernel-session stack observes exactly these
    /// text/cursor/mode changes. This battery IS the answer to "how much of vi
    /// can we test headless" — the normal-mode editing surface, in full.
    mod coverage {
        use super::*;

        /// `(initial, keys, expected_text)` — assert the resulting buffer.
        /// Feed `keys` as the kernel does: an intent ends a batch, and the
        /// keys after it run as the next one.
        fn case(initial: &str, keys: &str, expected: &str) {
            let mut ed = EditorCore::new(initial);
            ed.apply_keys(keys);
            while let Some(rest) = ed.take_rest() {
                ed.apply_pending(rest);
            }
            assert_eq!(ed.text(), expected, "keys {keys:?} on {initial:?}");
        }

        #[test]
        fn operators_motions_counts() {
            case("hello", "x", "ello"); // delete char
            case("hello", "3x", "lo"); // count
            case("hello world", "dw", "world"); // delete word
            case("foo bar", "wde", "foo "); // motion then delete-to-word-end
            case("hello world", "cwbye<Esc>", "bye world"); // change word
            case("hello", "rZ", "Zello"); // replace char
        }

        #[test]
        fn linewise_and_inserts() {
            case("a\nb\nc", "dd", "b\nc"); // delete line
            case("a\nb\nc", "2dd", "c"); // count linewise
            case("hi", "A!<Esc>", "hi!"); // append-EOL insert
            case("a", "onew<Esc>", "a\nnew"); // open line below
        }

        #[test]
        fn registers_yank_and_paste() {
            case("x", "yyp", "x\nx"); // yank line, paste below
            case("a\nb", "ddp", "b\na"); // delete line, paste below
        }

        #[test]
        fn undo_and_redo() {
            case("hello", "xu", "hello"); // delete then undo
            case("hello", "xu<C-r>", "ello"); // delete, undo, redo (Ctrl-R)
        }

        #[test]
        fn visual_mode_operator() {
            case("hello world", "v$d", ""); // visual to EOL, delete the line
        }

        #[test]
        fn find_char_is_a_motion() {
            // `f` doesn't change text; it moves the cursor onto the target.
            let mut ed = EditorCore::new("hello world");
            ed.apply_keys("fw");
            assert_eq!(ed.text(), "hello world");
            assert_eq!(ed.cursor(), 6, "f w lands on the 'w' of world");
        }
    }

    mod paragraph {
        use super::*;

        // Lines:  0 one  1 two  2 ""  3 ""  4 three  5 "  "  6 four  7 ""  8 last
        const TEXT: &str = "one\ntwo\n\n\nthree\n  \nfour\n\nlast";

        fn at(ed: &mut EditorCore) -> (usize, usize) {
            let text = ed.text();
            line_col(&text, ed.cursor())
        }

        /// The cursor after `keys` with it first placed at `from`.
        fn land(text: &str, from: (usize, usize), keys: &str) -> (usize, usize) {
            let mut ed = EditorCore::new(text);
            ed.set_cursor(from.0, from.1);
            ed.apply_keys(keys);
            assert_eq!(ed.text(), text, "{keys:?} is a motion");
            assert_eq!(ed.take_commands(), None, "{keys:?} reports nothing");
            at(&mut ed)
        }

        #[test]
        fn close_brace_goes_to_the_next_empty_line_then_the_end() {
            assert_eq!(land(TEXT, (0, 2), "}"), (2, 0));
            assert_eq!(land(TEXT, (2, 0), "}"), (7, 0), "a whitespace-only line is not blank");
            assert_eq!(land(TEXT, (3, 0), "}"), (7, 0));
            assert_eq!(land(TEXT, (7, 0), "}"), (8, 3), "the last character of the last line");
            assert_eq!(land(TEXT, (8, 3), "}"), (8, 3));
            assert_eq!(land(TEXT, (8, 0), "}"), (8, 3));
        }

        #[test]
        fn open_brace_goes_to_the_previous_empty_line_then_the_start() {
            assert_eq!(land(TEXT, (8, 2), "{"), (7, 0));
            assert_eq!(land(TEXT, (7, 0), "{"), (3, 0), "the nearest line of an empty run");
            assert_eq!(land(TEXT, (3, 0), "{"), (0, 0), "from inside a run, past the paragraph above");
            assert_eq!(land(TEXT, (1, 2), "{"), (0, 0));
            assert_eq!(land(TEXT, (0, 2), "{"), (0, 0));
            assert_eq!(land(TEXT, (0, 0), "{"), (0, 0));
        }

        #[test]
        fn counts_repeat_the_motion() {
            assert_eq!(land(TEXT, (0, 0), "2}"), (7, 0));
            assert_eq!(land(TEXT, (0, 0), "3}"), (8, 3));
            assert_eq!(land(TEXT, (8, 0), "2{"), (3, 0));
            assert_eq!(land(TEXT, (8, 0), "3{"), (0, 0));
        }

        /// As in vim, a count that runs out of buffer does not move.
        #[test]
        fn a_count_past_the_end_leaves_the_cursor() {
            assert_eq!(land(TEXT, (1, 1), "4}"), (1, 1));
            assert_eq!(land(TEXT, (1, 1), "999999999}"), (1, 1));
            assert_eq!(land(TEXT, (8, 1), "4{"), (8, 1));
            assert_eq!(land(TEXT, (8, 1), "999999999{"), (8, 1));
        }

        #[test]
        fn empty_and_small_buffers() {
            assert_eq!(land("", (0, 0), "}"), (0, 0));
            assert_eq!(land("", (0, 0), "{"), (0, 0));
            assert_eq!(land("hello", (0, 0), "}"), (0, 4));
            assert_eq!(land("hello", (0, 4), "{"), (0, 0));
            // The buffer drops one final newline, leaving one trailing empty line.
            let mut ed = EditorCore::new("a\n\n");
            ed.apply_keys("}");
            assert_eq!(at(&mut ed), (1, 0));
            assert_eq!(land("\n\nabc", (2, 2), "{"), (1, 0), "leading empty lines");
            assert_eq!(land("\n\nabc", (0, 0), "}"), (2, 2));
        }

        #[test]
        fn columns_count_chars_not_bytes() {
            let text = "héllo ✓\n\n日本語";
            assert_eq!(land(text, (0, 3), "}"), (1, 0));
            assert_eq!(land(text, (1, 0), "}"), (2, 2));
            assert_eq!(land(text, (2, 2), "{"), (1, 0));
            assert_eq!(land(text, (1, 0), "{"), (0, 0));
        }

        #[test]
        fn vertical_motion_after_a_brace_keeps_the_column() {
            assert_eq!(land(TEXT, (0, 2), "}k"), (1, 0));
            assert_eq!(land(TEXT, (0, 2), "}j"), (3, 0));
            assert_eq!(land(TEXT, (8, 2), "{k"), (6, 0));
            assert_eq!(land("abcdef\nabc\n\nwxyz", (0, 0), "2}k"), (2, 0));
            assert_eq!(land("abcdef\nabcdef", (0, 0), "}k"), (0, 5));
        }

        #[test]
        fn charwise_visual_extends_the_selection() {
            let mut ed = EditorCore::new(TEXT);
            ed.apply_keys("lv}");
            assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![1..9])));
            ed.apply_keys("}");
            assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![1..25])));
            ed.apply_keys("{");
            assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![1..10])), "it shrinks back");
            ed.apply_keys("{");
            assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![0..2])), "and crosses the anchor");
            assert_eq!(ed.mode().as_deref(), Some("-- VISUAL --"));
        }

        #[test]
        fn linewise_and_blockwise_visual_extend_the_selection() {
            let mut ed = EditorCore::new(TEXT);
            ed.apply_keys("V}");
            assert_eq!(spans(&mut ed), Some((SelectionShape::Linewise, vec![0..9])));
            ed.apply_keys("d");
            assert_eq!(ed.text(), "\nthree\n  \nfour\n\nlast");

            let mut ed = EditorCore::new("ab\ncd\n\nef");
            ed.apply_keys("<C-v>}");
            assert_eq!(at(&mut ed), (2, 0));
            assert_eq!(spans(&mut ed), Some((SelectionShape::Blockwise, vec![0..1, 3..4])));
        }

        #[test]
        fn braces_are_text_in_insert_mode_and_the_bars() {
            let mut ed = EditorCore::new("");
            ed.apply_keys("i{}<Esc>");
            assert_eq!(ed.text(), "{}");
            ed.apply_keys(":}{");
            assert_eq!(ed.command_line().as_deref(), Some(":}{"));
            ed.apply_keys("<Esc>/{}");
            assert_eq!(ed.command_line().as_deref(), Some("/{}"));
        }

        /// Operators and text objects over paragraphs are refused whole.
        #[test]
        fn operators_and_text_objects_change_nothing_and_say_so() {
            for keys in [
                "d}", "d{", "2d}", "\"ad}", "y}", "y{", "c}", "c{", "3c}", ">}", "<lt>}", "gU}", "dip", "dap", "cip",
                "cap", "yip", "yap",
            ] {
                let mut ed = EditorCore::new(TEXT);
                ed.apply_keys("yy");
                ed.take_register_writes();
                ed.set_cursor(4, 2);
                let cursor = ed.cursor();
                let ops = ed.apply_keys(keys);
                assert!(ops.is_empty(), "{keys:?}: {ops:?}");
                assert_eq!(ed.text(), TEXT, "{keys:?}");
                assert_eq!(ed.cursor(), cursor, "{keys:?}");
                assert_eq!(ed.mode(), None, "{keys:?}");
                assert!(ed.take_register_writes().is_empty(), "{keys:?}");
                assert!(matches!(ed.take_commands(), Some(Err(_))), "{keys:?} says so");
                // The next keys are normal-mode commands.
                ed.apply_keys("x");
                assert_eq!(ed.text(), TEXT.replace("three", "thee"), "{keys:?} then x");
                ed.apply_keys("u");
                assert_eq!(ed.text(), TEXT, "{keys:?} then x, u");
            }
        }

        #[test]
        fn keys_after_a_refused_change_run_in_normal_mode() {
            let mut ed = EditorCore::new(TEXT);
            ed.apply_keys("c}x");
            let rest = ed.take_rest().expect("the message ends the batch");
            ed.apply_pending(rest);
            assert_eq!(ed.text(), &TEXT[1..]);
            assert_eq!(ed.mode(), None);

        }

        /// Neither the refused command nor an older change is what `.` then
        /// does.
        #[test]
        fn dot_after_a_refused_edit_changes_nothing() {
            for refused in ["c}", "d}", "cip"] {
                let mut ed = EditorCore::new(TEXT);
                ed.apply_keys("x.");
                let text = ed.text();
                ed.apply_keys(refused);
                ed.apply_keys(".");
                assert_eq!(ed.text(), text, "{refused:?}");
                assert_eq!(ed.mode(), None, "{refused:?}");
            }
        }

        #[test]
        fn a_text_object_in_visual_mode_keeps_the_selection() {
            for keys in ["ip", "ap"] {
                let mut ed = EditorCore::new(TEXT);
                ed.apply_keys("vl");
                let before = spans(&mut ed);
                ed.apply_keys(keys);
                assert_eq!(spans(&mut ed), before, "{keys:?}");
                assert_eq!(ed.mode().as_deref(), Some("-- VISUAL --"), "{keys:?}");
                assert!(matches!(ed.take_commands(), Some(Err(_))), "{keys:?} says so");
            }
        }
    }

    mod set_cursor {
        use super::*;

        #[test]
        fn places_the_cursor_by_line_and_column() {
            let mut ed = EditorCore::new("alpha\nbeta\ngamma");
            ed.set_cursor(1, 2);
            assert_eq!(ed.cursor(), "alpha\n".len() + 2);
            ed.set_cursor(0, 0);
            assert_eq!(ed.cursor(), 0);
        }

        #[test]
        fn clamps_a_line_past_the_end_to_the_last_line() {
            let mut ed = EditorCore::new("alpha\nbe");
            ed.set_cursor(99, 1);
            assert_eq!(ed.cursor(), "alpha\n".len() + 1);
        }

        #[test]
        fn a_column_past_the_end_stops_on_the_last_character_in_normal_mode() {
            let mut ed = EditorCore::new("alpha\nbe");
            ed.set_cursor(0, 99);
            assert_eq!(ed.cursor(), 4);
            ed.set_cursor(0, 5);
            assert_eq!(ed.cursor(), 4, "one past the end is still past the end");
            let mut empty = EditorCore::new("a\n\nb");
            empty.set_cursor(1, 7);
            assert_eq!(empty.cursor(), 2, "an empty line holds column 0");
        }

        #[test]
        fn a_column_past_the_end_rests_after_the_last_character_in_insert_mode() {
            let mut ed = EditorCore::new("alpha");
            ed.apply_keys("i");
            ed.set_cursor(0, 99);
            assert_eq!(ed.cursor(), 5);
            ed.apply_keys("X<Esc>");
            assert_eq!(ed.text(), "alphaX");
        }

        #[test]
        fn edits_nothing_and_leaves_no_undo_entry_or_register() {
            let mut ed = EditorCore::new("hello\nworld");
            ed.apply_keys("yy");
            assert_eq!(ed.take_register_writes().len(), 1);
            ed.set_cursor(1, 3);
            assert_eq!(ed.text(), "hello\nworld");
            assert!(ed.take_register_writes().is_empty(), "registers are untouched");
            ed.apply_keys("u");
            assert_eq!(ed.text(), "hello\nworld", "undo has nothing to undo");

            // An edit after the move is the one undo step.
            ed.set_cursor(0, 1);
            ed.apply_keys("x");
            assert_eq!(ed.text(), "hllo\nworld");
            ed.set_cursor(1, 0);
            ed.apply_keys("u");
            assert_eq!(ed.text(), "hello\nworld", "one undo reverses the one edit");
        }
    }

    /// Registers move from one core to the next; everything that belongs to
    /// one buffer stays behind.
    mod registers {
        use super::*;

        /// `dd` in one draft, `p` in the next: the line lands on its own line
        /// below the cursor, as one vim instance would put it.
        #[test]
        fn a_deleted_line_puts_linewise_in_the_next_core() {
            let mut first = EditorCore::new("one\ntwo");
            first.apply_keys("dd");
            assert_eq!(first.text(), "two");
            let mut next = EditorCore::with_registers("alpha\nbeta", first.take_registers());
            next.apply_keys("p");
            assert_eq!(next.text(), "alpha\none\nbeta");
        }

        #[test]
        fn a_charwise_yank_stays_charwise() {
            let mut first = EditorCore::new("hello world");
            first.apply_keys("yw");
            let mut next = EditorCore::with_registers("abc", first.take_registers());
            next.apply_keys("p");
            assert_eq!(next.text(), "ahello bc");
        }

        /// The numbered delete ring and the named registers move too.
        #[test]
        fn the_delete_ring_and_named_registers_move() {
            let mut first = EditorCore::new("a\nb\nc");
            first.apply_keys("\"qyydddd");
            let mut next = EditorCore::with_registers("x", first.take_registers());
            next.apply_keys("\"2p\"qp");
            assert_eq!(next.text(), "x\na\na");
        }

        /// A yank from outside the buffer puts like one made inside it.
        #[test]
        fn an_outside_yank_puts_linewise_and_charwise() {
            let mut ed = EditorCore::new("alpha\nbeta");
            ed.yank(&Yank::lines("one\ntwo"));
            ed.apply_keys("p");
            assert_eq!(ed.text(), "alpha\none\ntwo\nbeta");
            let mut ed = EditorCore::new("abc");
            ed.yank(&Yank { text: "XY".into(), linewise: false });
            ed.apply_keys("p");
            assert_eq!(ed.text(), "aXYbc");
        }

        /// Only a `y` or an outside yank records a yank write; a delete or a
        /// change records something else.
        #[test]
        fn only_a_yank_records_a_yank_write() {
            fn yanks(ed: &mut EditorCore) -> Vec<(String, RegisterShape)> {
                ed.take_register_writes()
                    .into_iter()
                    .filter(|w| w.kind == RegisterWriteKind::Yank)
                    .map(|w| (w.text, w.shape))
                    .collect()
            }
            let mut ed = EditorCore::new("one\ntwo\nthree");
            ed.apply_keys("yy");
            assert_eq!(yanks(&mut ed), [("one\n".to_string(), RegisterShape::Linewise)]);
            ed.apply_keys("jdd");
            assert_eq!(yanks(&mut ed), [], "a delete is not a yank");
            for keys in ["x", "D", "cwz<Esc>", "S<Esc>", "\"add", "vld"] {
                ed.apply_keys(keys);
                assert_eq!(yanks(&mut ed), [], "{keys} is not a yank");
            }
            ed.apply_keys("ggOthree four<Esc>0");
            ed.take_register_writes();
            ed.apply_keys("yw");
            assert_eq!(yanks(&mut ed), [("three ".to_string(), RegisterShape::Charwise)]);
            ed.yank(&Yank::lines("outside"));
            assert_eq!(yanks(&mut ed), [("outside\n".to_string(), RegisterShape::Linewise)]);
        }

        /// `put` is `p` in normal mode and typed text in insert mode.
        #[test]
        fn put_is_p_in_normal_mode_and_text_at_the_cursor_in_insert_mode() {
            let mut ed = EditorCore::new("alpha\nbeta");
            ed.yank(&Yank::lines("one"));
            let ops = ed.put();
            assert_eq!(ed.text(), "alpha\none\nbeta");
            assert!(!ops.is_empty(), "the put is reported as edits");

            let mut ed = EditorCore::new("ab");
            ed.yank(&Yank { text: "XY".into(), linewise: false });
            ed.apply_keys("a");
            ed.put();
            assert_eq!(ed.text(), "aXYb");
            assert_eq!(ed.mode().as_deref(), Some("-- INSERT --"), "the put leaves insert mode alone");
        }

        #[test]
        fn put_into_an_empty_buffer_leaves_no_blank_line() {
            let mut ed = EditorCore::new("");
            ed.yank(&Yank::lines("one\ntwo"));
            ed.put();
            assert_eq!(ed.text(), "one\ntwo");
        }

        /// A half-typed command never takes the put as its argument.
        #[test]
        fn put_drops_a_pending_command_first() {
            for pending in ["r", "f", "3", "d", "\"", "m"] {
                let mut ed = EditorCore::new("apple pie");
                ed.yank(&Yank::lines("one"));
                ed.apply_keys(pending);
                ed.put();
                assert_eq!(ed.text(), "apple pie\none", "after a pending `{pending}`");
                ed.apply_keys("x");
                assert_eq!(ed.text(), "apple pie\nne", "`{pending}` is gone, `x` deletes one char");
            }
            let mut ed = EditorCore::new("");
            ed.yank(&Yank::lines("one"));
            ed.apply_keys("3");
            ed.put();
            ed.apply_keys("0x");
            assert_eq!(ed.text(), "ne", "a count before a put into an empty buffer is dropped");
        }

        /// Visual `p` replaces the selection, and the bar refuses a put.
        #[test]
        fn put_replaces_a_selection_and_the_bar_refuses_it() {
            let mut ed = EditorCore::new("abc");
            ed.yank(&Yank { text: "XY".into(), linewise: false });
            ed.apply_keys("vl");
            ed.put();
            assert_eq!(ed.text(), "XYc");
            assert_eq!(ed.mode(), None);

            for bar in [":", "/"] {
                let mut ed = EditorCore::new("abc");
                ed.yank(&Yank::lines("one"));
                ed.apply_keys(bar);
                assert!(ed.put().is_empty());
                assert_eq!(ed.text(), "abc");
                assert_eq!(ed.command_line().as_deref(), Some(bar));
            }
        }

        #[test]
        fn put_with_empty_registers_changes_nothing() {
            let mut ed = EditorCore::new("ab");
            assert!(ed.put().is_empty());
            ed.apply_keys("i");
            assert!(ed.put().is_empty());
            assert_eq!(ed.text(), "ab");
        }

        /// A register given to a live core replaces the one it had, and the
        /// core it was taken from is left with empty registers.
        #[test]
        fn taking_leaves_empty_registers_and_giving_replaces() {
            let mut first = EditorCore::new("kept");
            first.apply_keys("yy");
            let mut second = EditorCore::new("other");
            second.apply_keys("yy");
            second.give_registers(first.take_registers());
            second.apply_keys("p");
            assert_eq!(second.text(), "other\nkept");
            first.apply_keys("p");
            assert_eq!(first.text(), "kept", "the registers left with the take");
        }

        /// Cursor, marks, an open `:` line and undo history belong to one
        /// buffer and never reach the next core.
        #[test]
        fn buffer_local_state_stays_behind() {
            let mut first = EditorCore::new("one\ntwo\nthree");
            first.apply_keys("jmaxyy:abc");
            assert_eq!(first.command_line().as_deref(), Some(":abc"));
            let mut next = EditorCore::with_registers("alpha\nbeta\ngamma\ndelta", first.take_registers());
            assert_eq!(next.cursor(), 0, "the cursor starts at the top of the new text");
            assert_eq!(next.command_line(), None, "the `:` line stays with its core");
            assert_eq!(next.mode(), None);
            next.apply_keys("u");
            assert_eq!(next.text(), "alpha\nbeta\ngamma\ndelta", "nothing to undo in a new core");
            next.apply_keys("G'a");
            assert_eq!(next.cursor(), "alpha\nbeta\ngamma\n".chars().count(), "mark a was set in another buffer");
            next.apply_keys("p");
            assert_eq!(next.text(), "alpha\nbeta\ngamma\ndelta\nwo", "the registers did move");
        }
    }

    /// Each key's write to the text registers is recorded, and another
    /// store that applies the writes in order holds the same text registers.
    mod register_writes {
        use super::*;

        fn write(kind: RegisterWriteKind, text: &str, shape: RegisterShape) -> RegisterWrite {
            RegisterWrite { kind, text: text.to_string(), shape }
        }

        fn writes_of(initial: &str, keys: &str) -> Vec<RegisterWrite> {
            let mut ed = EditorCore::new(initial);
            ed.apply_keys(keys);
            ed.take_register_writes()
        }

        #[test]
        fn a_yank_is_a_yank_write() {
            assert_eq!(
                writes_of("one\ntwo", "yy"),
                [write(RegisterWriteKind::Yank, "one\n", RegisterShape::Linewise)]
            );
            assert_eq!(
                writes_of("hello world", "yw"),
                [write(RegisterWriteKind::Yank, "hello ", RegisterShape::Charwise)]
            );
        }

        #[test]
        fn a_line_delete_and_a_small_delete_are_delete_writes() {
            assert_eq!(
                writes_of("one\ntwo", "dd"),
                [write(RegisterWriteKind::Delete, "one\n", RegisterShape::Linewise)]
            );
            assert_eq!(
                writes_of("hello world", "dw"),
                [write(RegisterWriteKind::Delete, "hello ", RegisterShape::Charwise)]
            );
        }

        #[test]
        fn a_named_yank_and_a_named_delete_are_named_writes() {
            assert_eq!(
                writes_of("one\ntwo", "\"ayy"),
                [write(RegisterWriteKind::Named('a'), "one\n", RegisterShape::Linewise)]
            );
            assert_eq!(
                writes_of("one\ntwo", "\"bdd"),
                [write(RegisterWriteKind::Named('b'), "one\n", RegisterShape::Linewise)]
            );
            // `"A` appends: the write carries the register's whole new text.
            assert_eq!(
                writes_of("one\ntwo", "\"ayyj\"Ayy").last(),
                Some(&write(RegisterWriteKind::Named('a'), "one\ntwo\n", RegisterShape::Linewise))
            );
        }

        /// The unnamed register taking the text `"0` holds is a yank even
        /// though `"0` itself did not change.
        #[test]
        fn yanking_the_text_of_0_after_a_delete_is_a_yank() {
            let mut ed = EditorCore::new("one\none\ntwo");
            ed.apply_keys("yyjjdd");
            ed.take_register_writes();
            ed.apply_keys("ggyy");
            assert_eq!(
                ed.take_register_writes(),
                [write(RegisterWriteKind::Yank, "one\n", RegisterShape::Linewise)]
            );
        }

        /// A small delete of the text `"-` already holds, after a yank, still
        /// changes the unnamed register: a delete.
        #[test]
        fn a_small_delete_of_the_text_of_minus_is_a_delete() {
            let mut ed = EditorCore::new("aab");
            ed.apply_keys("xlyl");
            ed.take_register_writes();
            ed.apply_keys("0x");
            assert_eq!(
                ed.take_register_writes(),
                [write(RegisterWriteKind::Delete, "a", RegisterShape::Charwise)]
            );
        }

        #[test]
        fn keys_that_write_no_register_record_nothing() {
            assert!(writes_of("one\ntwo", "jkliX<Esc>u").is_empty());
            assert!(writes_of("one\ntwo", "\"_dd").is_empty(), "the black hole register is not a text register");
            let mut ed = EditorCore::new("one");
            ed.apply_keys("yy");
            ed.take_register_writes();
            ed.apply_keys("yy");
            assert!(ed.take_register_writes().is_empty(), "yanking held text changes nothing");
        }

        /// Recording a macro into `"a` is not a text write: the unnamed
        /// register keeps its text.
        #[test]
        fn recording_a_macro_records_no_write() {
            assert!(writes_of("one\ntwo", "qajq").is_empty());
        }

        #[test]
        fn one_write_per_key_in_order_and_take_drains() {
            let mut ed = EditorCore::new("one\ntwo\nthree");
            ed.apply_keys("yyjdd");
            assert_eq!(
                ed.take_register_writes(),
                [
                    write(RegisterWriteKind::Yank, "one\n", RegisterShape::Linewise),
                    write(RegisterWriteKind::Delete, "two\n", RegisterShape::Linewise),
                ]
            );
            assert!(ed.take_register_writes().is_empty());
        }

        #[test]
        fn a_yank_from_outside_and_a_put_record_like_keys() {
            let mut ed = EditorCore::new("alpha");
            ed.yank(&Yank::lines("outside"));
            assert_eq!(
                ed.take_register_writes(),
                [write(RegisterWriteKind::Yank, "outside\n", RegisterShape::Linewise)]
            );
            ed.yank(&Yank::lines("outside"));
            assert!(ed.take_register_writes().is_empty(), "the same yank again changes nothing");
            ed.put();
            assert!(ed.take_register_writes().is_empty(), "`p` writes no register");
        }

        #[test]
        fn a_key_event_records_its_write() {
            let mut ed = EditorCore::new("one\ntwo");
            ed.apply_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
            ed.apply_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
            assert_eq!(
                ed.take_register_writes(),
                [write(RegisterWriteKind::Delete, "one\n", RegisterShape::Linewise)]
            );
        }

        /// The headline: `dd` here, the writes applied there, `p` there puts
        /// the same lines, and the two stores hold the same text registers.
        #[test]
        fn applied_writes_converge_two_stores() {
            let mut here = EditorCore::new("one\ntwo\nthree four\nfive");
            here.apply_keys("dd\"ayyjdwyyjdd");
            let writes = here.take_register_writes();
            assert_eq!(writes.len(), 5);

            let mut there = Registers::default();
            for w in &writes {
                there.apply(w).unwrap();
            }
            assert_eq!(there.text_cells(), here.take_registers().text_cells());

            let mut ed = EditorCore::with_registers("x", there);
            ed.apply_keys("p");
            assert_eq!(ed.text(), "x\nfive", "the unnamed register is the last delete");
            ed.apply_keys("\"2p\"ap\"-p");
            assert_eq!(ed.text(), "x\nfive\none\ntthree wo", "the ring, \"a and \"- converge");
        }

        #[test]
        fn a_small_delete_lands_in_minus_and_a_named_write_in_its_register() {
            let mut regs = Registers::default();
            regs.apply(&write(RegisterWriteKind::Delete, "word", RegisterShape::Charwise)).unwrap();
            regs.apply(&write(RegisterWriteKind::Named('a'), "kept\n", RegisterShape::Linewise)).unwrap();
            let mut ed = EditorCore::with_registers("x", regs);
            ed.apply_keys("\"-p");
            assert_eq!(ed.text(), "xword");
            ed.apply_keys("\"ap");
            assert_eq!(ed.text(), "xword\nkept");
            let regs = ed.take_registers();
            assert_eq!(regs.cell('1'), None, "a small delete leaves the ring alone");
            assert_eq!(regs.cell('"').map(|c| c.text), Some("kept\n".to_string()));
        }

        /// A write that names `"1`–`"9` or `"-` replays into that register:
        /// the delete ring does not shift.
        #[test]
        fn a_write_to_a_numbered_or_small_delete_register_by_name_replays_in_place() {
            for (keys, name) in [("\"1yy", '1'), ("\"3yy", '3'), ("\"2dd", '2'), ("\"-yy", '-')] {
                let mut here = EditorCore::new("one\ntwo\nthree");
                here.apply_keys("ddyy");
                let mut there = Registers::default();
                for w in &here.take_register_writes() {
                    there.apply(w).unwrap();
                }
                here.apply_keys(keys);
                let writes = here.take_register_writes();
                assert_eq!(writes, [write(RegisterWriteKind::Named(name), "two\n", RegisterShape::Linewise)], "{keys}");
                assert_eq!(Registers::targets(&writes[0]), vec![name], "{keys}");
                there.apply(&writes[0]).unwrap();
                assert_eq!(there.text_cells(), here.take_registers().text_cells(), "{keys}");
            }
        }

        /// A store holding the writes so far, then `keys`: the writes `keys`
        /// made, after checking the two stores hold the same text registers.
        fn converge(keys: &str) -> Vec<RegisterWrite> {
            let mut here = EditorCore::new("one\ntwo\nthree");
            here.apply_keys("yyjddk");
            let mut there = Registers::default();
            for w in &here.take_register_writes() {
                there.apply(w).unwrap();
            }
            here.apply_keys("j");
            here.apply_keys(keys);
            let writes = here.take_register_writes();
            for w in &writes {
                there.apply(w).unwrap();
            }
            assert_eq!(there.text_cells(), here.take_registers().text_cells(), "{keys}");
            writes
        }

        #[test]
        fn a_delete_into_a_named_register_converges_without_shifting_the_ring() {
            assert_eq!(
                converge("\"bdd"),
                [write(RegisterWriteKind::Named('b'), "three\n", RegisterShape::Linewise)]
            );
        }

        /// The editor keeps no clipboard register, so `"+` and `"*` yank and
        /// delete as no register does.
        #[test]
        fn a_yank_or_delete_to_a_clipboard_register_is_a_yank_or_delete() {
            for (keys, kind) in [
                ("\"+yy", RegisterWriteKind::Yank),
                ("\"*yy", RegisterWriteKind::Yank),
                ("\"+dd", RegisterWriteKind::Delete),
                ("\"*dd", RegisterWriteKind::Delete),
            ] {
                assert_eq!(converge(keys), [write(kind, "three\n", RegisterShape::Linewise)], "{keys}");
            }
        }

        /// A by-name write of text its register already holds still sets the
        /// unnamed register, and is not a delete.
        #[test]
        fn a_named_yank_of_held_text_replays_without_touching_the_ring() {
            for (keys, name) in [("\"ayy", 'a'), ("\"1yy", '1')] {
                let mut ed = EditorCore::new("one\ntwo");
                ed.apply_keys(keys);
                ed.apply_keys("jyyk");
                ed.take_register_writes();
                ed.apply_keys(keys);
                assert_eq!(
                    ed.take_register_writes(),
                    [write(RegisterWriteKind::Named(name), "one\n", RegisterShape::Linewise)],
                    "{keys}"
                );
            }
        }

        /// The editor has no macros: modalkit's record and replay actions are
        /// dropped, so `"a`–`"z` hold only text and `replace_text` replaces
        /// all of them. If this fails because macros now record, decide what
        /// `replace_text` (`:regpull`) keeps and how a recording reaches the
        /// other stores before changing the assertion.
        #[test]
        fn q_and_at_record_and_replay_no_macro() {
            let mut ed = EditorCore::new("one\ntwo");
            ed.apply_keys("qajq@a");
            assert!(ed.take_register_writes().is_empty());
            assert!(ed.take_registers().text_cells().is_empty());
        }

        #[test]
        fn apply_refuses_a_name_that_no_write_can_name() {
            let mut regs = Registers::default();
            for bad in ['A', '0', '"', '+'] {
                assert!(regs.apply(&write(RegisterWriteKind::Named(bad), "x", RegisterShape::Charwise)).is_err());
            }
            assert!(regs.text_cells().is_empty(), "a refused write changes nothing");
        }

        #[test]
        fn text_cells_lists_the_nonempty_text_registers_in_order() {
            let mut ed = EditorCore::new("one\ntwo three");
            ed.apply_keys("\"ayyddyw");
            let names: String = ed.take_registers().text_cells().iter().map(|c| c.name).collect();
            assert_eq!(names, "\"01a");
        }

        /// What a write touches, for the table: `"0` for a yank, the ring or
        /// `"-` for a delete, the named register for a named write.
        #[test]
        fn targets_name_the_registers_a_write_sets() {
            let t = |kind, text| Registers::targets(&write(kind, text, RegisterShape::Charwise));
            assert_eq!(t(RegisterWriteKind::Yank, "x"), vec!['0']);
            assert_eq!(t(RegisterWriteKind::Delete, "x"), vec!['-']);
            assert_eq!(t(RegisterWriteKind::Delete, "x\n"), ('1'..='9').collect::<Vec<_>>());
            assert_eq!(t(RegisterWriteKind::Named('q'), "x"), vec!['q']);
        }

        fn row(seq: u64, name: char, text: &str) -> (u64, RegisterText) {
            (seq, RegisterText { name, text: text.to_string(), shape: RegisterShape::Linewise })
        }

        /// Rows put in sequence order leave the unnamed register equal to
        /// the latest; a ring shift's rows share a sequence number and `"1`
        /// goes last.
        #[test]
        fn from_rows_puts_in_sequence_order_with_1_last() {
            let rows = vec![
                row(4, '1', "new\n"),
                row(4, '2', "old\n"),
                row(1, '0', "yanked\n"),
                row(3, 'a', "named\n"),
            ];
            let regs = Registers::from_rows(rows).unwrap();
            assert_eq!(regs.cell('"').map(|c| c.text), Some("new\n".to_string()));
            let mut ed = EditorCore::with_registers("x", regs);
            ed.apply_keys("\"0p\"ap\"2p");
            assert_eq!(ed.text(), "x\nyanked\nnamed\nold");

            let regs = Registers::from_rows(vec![row(1, '1', "del\n"), row(2, '0', "yank\n")]).unwrap();
            assert_eq!(regs.cell('"').map(|c| c.text), Some("yank\n".to_string()));
        }

        #[test]
        fn from_rows_refuses_a_name_that_is_not_a_stored_register() {
            for bad in ['"', 'A', '+'] {
                assert!(Registers::from_rows(vec![row(1, bad, "x")]).is_err(), "{bad:?}");
            }
        }

        /// `:regpull`: the text registers become the snapshot's, empty where
        /// the snapshot has none; the last search stays.
        #[test]
        fn replace_text_takes_the_snapshot_and_keeps_the_rest() {
            let mut kernel = EditorCore::new("k1\nk2");
            kernel.apply_keys("\"byyjdd");
            let snapshot = kernel.take_registers().text_cells();

            let mut client = EditorCore::new("one\ntwo three\nfour");
            client.apply_keys("\"ayyjdwyy/four<CR>");
            let mut regs = client.take_registers();
            regs.replace_text(&snapshot).unwrap();
            assert_eq!(regs.text_cells(), snapshot);

            let mut ed = EditorCore::with_registers("x\nfour", regs);
            ed.apply_keys("p");
            assert_eq!(ed.text(), "x\nk2\nfour", "the unnamed register is the kernel's");
            ed.apply_keys("ggn");
            assert_eq!(ed.cursor(), "x\nk2\n".chars().count(), "the search pattern stays");
        }

        /// The unnamed register can hold text no other register does (the
        /// register that held it was written by a row alone); the snapshot
        /// still carries it.
        #[test]
        fn replace_text_sets_an_unnamed_register_no_other_register_holds() {
            let mut regs = Registers::default();
            let only = RegisterText { name: '"', text: "alone".into(), shape: RegisterShape::Charwise };
            regs.replace_text(std::slice::from_ref(&only)).unwrap();
            assert_eq!(regs.text_cells(), vec![only]);
        }
    }

    /// The bar is a separate buffer: neither an ex-command nor a search may
    /// leak its typed text into the document.
    #[test]
    fn command_line_keys_must_not_corrupt_the_buffer() {
        let mut ed = EditorCore::new("hello");
        ed.apply_keys(":d<CR>");
        assert_eq!(ed.text(), "hello", "an unhandled ex-command must not edit the buffer");

        let mut ed = EditorCore::new("hello world");
        let ops = ed.apply_keys("/wor<CR>");
        assert_eq!(ed.text(), "hello world", "a search must not edit the buffer");
        assert!(ops.is_empty(), "a search emits no EditOp");

        // ...and normal editing resumes once the bar closes, at the match.
        ed.apply_keys("x");
        assert_eq!(ed.text(), "hello orld", "editing resumes at the search match");
    }

    // ── Search (`/` `?` `n` `N`) ─────────────────────────────────────────────
    //
    // The bar submit stores the pattern in modalkit's last-search register and
    // runs the search motion the bar was focused with. The pattern is Rust
    // regex, like `:s`.

    mod search {
        use super::*;

        /// The error message a batch reported, if any.
        fn message(ed: &mut EditorCore) -> Option<String> {
            ed.take_commands().and_then(Result::err)
        }

        #[test]
        fn slash_moves_forward_to_the_next_match() {
            let mut ed = EditorCore::new("foo bar foo baz");
            let ops = ed.apply_keys("/ba<CR>");
            assert_eq!(ed.cursor(), 4, "/ba lands on bar");
            assert!(ops.is_empty());
            assert_eq!(ed.text(), "foo bar foo baz");
            assert_eq!(message(&mut ed), None, "a found match reports nothing");
            assert_eq!(ed.command_line(), None, "the bar closes on submit");
        }

        #[test]
        fn slash_skips_a_match_under_the_cursor() {
            let mut ed = EditorCore::new("foo bar foo baz");
            ed.apply_keys("/foo<CR>");
            assert_eq!(ed.cursor(), 8, "the match at the cursor is not the next one");
        }

        #[test]
        fn slash_wraps_to_the_top() {
            let mut ed = EditorCore::new("foo bar
baz");
            ed.apply_keys("j"); // line 1
            ed.apply_keys("/foo<CR>");
            assert_eq!(ed.cursor(), 0, "the search wraps past the end");
        }

        #[test]
        fn question_moves_backward_and_wraps() {
            let mut ed = EditorCore::new("foo bar foo baz");
            ed.apply_keys("$"); // offset 14
            ed.apply_keys("?foo<CR>");
            assert_eq!(ed.cursor(), 8, "?foo finds the previous foo");

            let mut ed = EditorCore::new("foo bar foo baz");
            ed.apply_keys("?baz<CR>");
            assert_eq!(ed.cursor(), 12, "?baz from the start wraps to the end");
        }

        #[test]
        fn n_repeats_and_capital_n_reverses() {
            let mut ed = EditorCore::new("a x a x a");
            ed.apply_keys("/a<CR>");
            assert_eq!(ed.cursor(), 4);
            ed.apply_keys("n");
            assert_eq!(ed.cursor(), 8);
            ed.apply_keys("n");
            assert_eq!(ed.cursor(), 0, "n wraps");
            ed.apply_keys("N");
            assert_eq!(ed.cursor(), 8, "N goes the other way and wraps");
            ed.apply_keys("N");
            assert_eq!(ed.cursor(), 4);
        }

        #[test]
        fn n_after_question_goes_backward() {
            let mut ed = EditorCore::new("a x a x a");
            ed.apply_keys("?a<CR>");
            assert_eq!(ed.cursor(), 8, "?a from the start wraps to the last a");
            ed.apply_keys("n");
            assert_eq!(ed.cursor(), 4, "n keeps the ? direction");
            ed.apply_keys("N");
            assert_eq!(ed.cursor(), 8, "N reverses it");
        }

        #[test]
        fn count_n_skips_matches() {
            let mut ed = EditorCore::new("a x a x a x a");
            ed.apply_keys("/a<CR>");
            assert_eq!(ed.cursor(), 4);
            ed.apply_keys("2n");
            assert_eq!(ed.cursor(), 12);
        }

        #[test]
        fn no_match_reports_and_leaves_the_cursor() {
            let mut ed = EditorCore::new("hello world");
            ed.apply_keys("w"); // offset 6
            let ops = ed.apply_keys("/zzz<CR>");
            assert!(ops.is_empty());
            assert_eq!(ed.cursor(), 6, "no match leaves the cursor");
            assert_eq!(ed.text(), "hello world");
            let msg = message(&mut ed).expect("no match reports a message");
            assert!(msg.contains("Pattern not found") && msg.contains("zzz"), "{msg}");
        }

        #[test]
        fn n_without_a_previous_search_reports() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys("l");
            ed.apply_keys("n");
            assert_eq!(ed.cursor(), 1, "n with no pattern does not move");
            let msg = message(&mut ed).expect("n with no pattern reports");
            assert!(msg.contains("No previous regular expression"), "{msg}");
        }

        #[test]
        fn n_after_a_failed_search_reports_again() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys("/zzz<CR>");
            assert!(message(&mut ed).is_some());
            ed.apply_keys("n");
            let msg = message(&mut ed).expect("n repeats the failing pattern");
            assert!(msg.contains("zzz"), "{msg}");
        }

        #[test]
        fn empty_pattern_reuses_the_last_one() {
            let mut ed = EditorCore::new("x a x b x");
            ed.apply_keys("/x<CR>");
            assert_eq!(ed.cursor(), 4);
            ed.apply_keys("/<CR>");
            assert_eq!(ed.cursor(), 8, "/<CR> searches for x again");
            assert_eq!(message(&mut ed), None);
            ed.apply_keys("?<CR>");
            assert_eq!(ed.cursor(), 4, "?<CR> reuses x backward");
        }

        #[test]
        fn empty_pattern_with_no_history_reports() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys("/<CR>");
            assert_eq!(ed.cursor(), 0);
            assert!(message(&mut ed).is_some_and(|m| m.contains("No previous regular expression")));
        }

        #[test]
        fn invalid_pattern_reports() {
            let mut ed = EditorCore::new("a[b");
            ed.apply_keys("/[<CR>");
            assert_eq!(ed.cursor(), 0);
            assert_eq!(ed.text(), "a[b");
            assert!(message(&mut ed).is_some_and(|m| m.contains("invalid search pattern")));
        }

        #[test]
        fn pattern_is_rust_regex() {
            let mut ed = EditorCore::new("ab 12 cd 345");
            ed.apply_keys("/\\b[0-9]+<CR>");
            assert_eq!(ed.cursor(), 3);
            ed.apply_keys("n");
            assert_eq!(ed.cursor(), 9, "\\b skips the 2 inside 12");
        }

        #[test]
        fn typing_in_the_search_bar_edits_nothing() {
            let mut ed = EditorCore::new("hello");
            let ops = ed.apply_keys("/xyz<BS>q");
            assert!(ops.is_empty(), "bar keystrokes emit no EditOp");
            assert_eq!(ed.text(), "hello");
            assert_eq!(ed.command_line().as_deref(), Some("/xyq"));
            let ops = ed.apply_keys("<Esc>");
            assert!(ops.is_empty());
            assert_eq!(ed.text(), "hello");
            assert_eq!(ed.cursor(), 0, "an aborted search does not move");
            assert_eq!(ed.take_commands(), None, "an aborted search reports nothing");
        }

        #[test]
        fn remote_text_reconciles_after_a_search() {
            let mut ed = EditorCore::new("hello world");
            ed.apply_keys("/wor<CR>");
            assert_eq!(ed.cursor(), 6);
            assert!(ed.apply_remote_text("AB hello world"));
            assert_eq!(ed.cursor(), 9, "the cursor tracks its char past a peer insert");
            ed.apply_keys("x");
            assert_eq!(ed.text(), "AB hello orld", "the next edit lands at the tracked cursor");
        }

        #[test]
        fn delete_to_a_search_match_is_an_edit() {
            let mut ed = EditorCore::new("one two three");
            let ops = ed.apply_keys("d/thr<CR>");
            assert_eq!(ed.text(), "three");
            assert_eq!(ops, vec![EditOp { offset: 0, insert: String::new(), delete: 8 }]);
        }
    }

    // ── Dot repeat (`.`) ─────────────────────────────────────────────────────
    //
    // `.` replays modalkit's last edit sequence through the same action loop
    // a typed change takes, so it emits the same kind of EditOps.

    mod dot {
        use super::*;

        /// Feed `keys` as the kernel does: an intent ends a batch, and the
        /// keys after it run as the next one.
        fn case(initial: &str, keys: &str, expected: &str) {
            let mut ed = EditorCore::new(initial);
            ed.apply_keys(keys);
            while let Some(rest) = ed.take_rest() {
                ed.apply_pending(rest);
            }
            assert_eq!(ed.text(), expected, "keys {keys:?} on {initial:?}");
        }

        #[test]
        fn repeats_x() {
            let mut ed = EditorCore::new("hello");
            ed.apply_keys("x");
            let ops = ed.apply_keys(".");
            assert_eq!(ed.text(), "llo");
            assert_eq!(ops, vec![EditOp { offset: 0, insert: String::new(), delete: 1 }]);
        }

        #[test]
        fn repeats_dw() {
            case("one two three", "dw.", "three");
        }

        #[test]
        fn repeats_ciw_with_its_inserted_text() {
            let mut ed = EditorCore::new("foo bar baz");
            ed.apply_keys("ciwX<Esc>w");
            let ops = ed.apply_keys(".");
            assert_eq!(ed.text(), "X X baz");
            assert_eq!(ed.mode(), None, "the repeat ends in normal mode");
            assert_eq!(ops, vec![EditOp { offset: 2, insert: "X".into(), delete: 3 }]);
        }

        #[test]
        fn repeats_append_at_end_of_line() {
            case("a\nbc", "A!<Esc>j.", "a!\nbc!");
        }

        #[test]
        fn repeats_dd() {
            case("a\nb\nc", "dd.", "c");
        }

        #[test]
        fn count_overrides_the_repeated_count() {
            // `x` then `3.` is `3x`.
            case("abcdef", "x3.", "ef");
            case("a b c d e", "dw2.", "d e");
        }

        #[test]
        fn an_overriding_count_sticks() {
            // vim: the count given to `.` replaces the change's count for
            // later repeats too.
            case("abcdefgh", "x2..", "fgh");
            case("abcdefgh", "x2.:w<CR>.", "fgh");
        }

        #[test]
        fn survives_an_ex_command() {
            let mut ed = EditorCore::new("abc");
            ed.apply_keys("x:w<CR>");
            assert_eq!(
                ed.take_commands(),
                Some(Ok(vec![CommandRequest::Write { force: false }]))
            );
            ed.apply_keys(".");
            assert_eq!(ed.text(), "c", "`.` after :w repeats the x");
        }

        #[test]
        fn survives_an_aborted_bar() {
            case("abc", "x:foo<Esc>.", "c");
        }

        #[test]
        fn a_newer_change_replaces_the_saved_one() {
            // `x`, a search (saves x), then `dw`: `.` must repeat dw, not x.
            case("ab cd ef gh", "x/e<CR>dw.", "b cd ");
        }

        #[test]
        fn a_motion_between_does_not_replace_the_change() {
            case("ab cd", "xw.", "b d");
        }

        #[test]
        fn a_search_between_does_not_replace_the_change() {
            case("ab cd", "x/d<CR>.", "b c");
        }

        #[test]
        fn nothing_to_repeat_is_a_noop() {
            let mut ed = EditorCore::new("hello");
            let ops = ed.apply_keys(".");
            assert!(ops.is_empty());
            assert_eq!(ed.text(), "hello");
        }

        #[test]
        fn dot_in_insert_mode_is_text() {
            case("", "ia.b<Esc>", "a.b");
        }
    }

    #[test]
    fn apply_remote_text_identical_is_a_noop() {
        // The self-write echo case: a session's own mirrored edit comes back
        // through the block flow as the same text. apply_remote_text must report
        // "nothing changed" so the caller skips it (no spurious push, no cursor
        // jump on every keystroke).
        let mut ed = EditorCore::new("hello");
        assert!(!ed.apply_remote_text("hello"), "identical text is a no-op");
        assert_eq!(ed.text(), "hello");
    }

    #[test]
    fn apply_remote_text_insert_before_cursor_shifts_it() {
        // Cursor sits on 'l' (offset 3) of "hello"; a peer inserts "AB" at the
        // start. The merged text is "ABhello" and the cursor tracks its char,
        // landing at offset 5.
        let mut ed = EditorCore::new("hello");
        ed.apply_keys("lll"); // move to offset 3
        assert_eq!(ed.cursor(), 3);
        assert!(ed.apply_remote_text("ABhello"));
        assert_eq!(ed.text(), "ABhello");
        assert_eq!(ed.cursor(), 5, "cursor shifted by the inserted length");
    }

    #[test]
    fn apply_remote_text_insert_after_cursor_leaves_it() {
        // Cursor at offset 1; a peer appends at the end. The cursor is unmoved.
        let mut ed = EditorCore::new("hello");
        ed.apply_keys("l"); // offset 1
        assert_eq!(ed.cursor(), 1);
        assert!(ed.apply_remote_text("hello world"));
        assert_eq!(ed.text(), "hello world");
        assert_eq!(ed.cursor(), 1, "an edit after the cursor doesn't move it");
    }

    #[test]
    fn apply_remote_text_merges_multiline_content() {
        // A peer's edit can introduce newlines; the cursor maps to the right
        // (line, col). Insert "x\n" before the cursor at offset 0.
        let mut ed = EditorCore::new("a");
        assert!(ed.apply_remote_text("x\na"));
        assert_eq!(ed.text(), "x\na");
    }

    /// The crossterm seam. A vim-notation string cannot carry a literal `<`
    /// — `parse_keys` reads it as the start of a `<Esc>`-style token — so a
    /// terminal client feeds decoded key events instead.
    #[test]
    fn apply_key_event_types_a_literal_less_than() {
        let mut ed = EditorCore::new("");
        for c in ['i', 'a', ' ', '<', ' ', 'b'] {
            ed.apply_key_event(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(ed.text(), "a < b");
    }

    /// Run `keys` against `text` on a thread, and fail instead of hanging the
    /// suite when the editor never returns.
    fn keys_within(text: &'static str, keys: &'static str) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut ed = EditorCore::new(text);
            ed.apply_keys(keys);
            let _ = tx.send(ed.text());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{keys:?} on {text:?} did not return within 5s"))
    }

    /// vi's `<C-a>` increments the number at or after the cursor, and does
    /// nothing on a line without one. The tui sends it with `Ctrl+A a`.
    #[test]
    fn ctrl_a_increments_or_does_nothing() {
        assert_eq!(keys_within("x 41", "<C-a>"), "x 42");
        assert_eq!(keys_within("hello", "<C-a>"), "hello");
        assert_eq!(keys_within("", "<C-a>"), "");
        assert_eq!(keys_within("", "<C-x>"), "");
    }

    /// A number too large to parse, or one the step would overflow, is left
    /// alone and the refusal is reported.
    #[test]
    fn ctrl_a_leaves_an_overflowing_number_alone() {
        assert_eq!(keys_within("99999999999999999999", "<C-a>"), "99999999999999999999");
        assert_eq!(keys_within("9223372036854775807", "<C-a>"), "9223372036854775807");
        assert_eq!(keys_within("x -9223372036854775808", "<C-x>"), "x -9223372036854775808");
        let mut ed = EditorCore::new("99999999999999999999");
        ed.apply_keys("<C-a>");
        assert_eq!(
            ed.take_commands(),
            Some(Err("number too large to change: 99999999999999999999".to_string()))
        );
    }

    /// The guard reads numbers the way modalkit does: digits, with a `-`
    /// directly before them.
    #[test]
    fn decimal_numbers_match_modalkit_words() {
        let found: Vec<&str> = decimal_numbers("a-5 b12-3 - 7x").collect();
        assert_eq!(found, ["-5", "12", "-3", "7"]);
        assert_eq!(keys_within("a-5", "<C-a>"), "a-4");
    }

    /// A bare `<` opens a token, so the notation spells a literal one `<lt>`.
    #[test]
    fn apply_keys_types_a_literal_less_than_with_lt() {
        let mut ed = EditorCore::new("");
        ed.apply_keys("ia <lt> b<Esc>");
        assert_eq!(ed.text(), "a < b");
    }

    /// `<lt>` is case-insensitive like every other key name.
    #[test]
    fn lt_token_is_case_insensitive() {
        let mut ed = EditorCore::new("");
        ed.apply_keys("i<LT><Lt><Esc>");
        assert_eq!(ed.text(), "<<");
    }

    /// The `<` operator needs the literal key: `<lt><lt>` is the two-key
    /// `<<` sequence. (modalkit 0.0.25 stubs the indent edit itself, so the
    /// buffer does not change; see docs/issues.md.)
    #[test]
    fn lt_lt_parses_as_two_less_than_keys() {
        assert_eq!(parse_keys("<lt><lt>"), vec![plain_key('<'), plain_key('<')]);
    }

    /// A bare `<` still opens a token: an unterminated one swallows the rest
    /// and an unknown `<foo>` is skipped, as before.
    #[test]
    fn bare_less_than_still_opens_a_token() {
        let mut ed = EditorCore::new("");
        ed.apply_keys("ia < b");
        assert_ne!(ed.text(), "a < b");
        let mut ed = EditorCore::new("");
        ed.apply_keys("ia<foo>b<Esc>");
        assert_eq!(ed.text(), "ab", "an unknown token is skipped");
        let mut ed = EditorCore::new("");
        ed.apply_keys("ia<Left");
        assert_eq!(ed.text(), "a", "an unterminated token is dropped");
    }

    fn numbered_lines(n: usize) -> String {
        (0..n).map(|n| format!("line{n}")).collect::<Vec<_>>().join("\n")
    }

    /// Insert mode may rest on the end of the line, so a page move keeps that
    /// column; normal mode clamps to the last character.
    #[test]
    fn page_move_in_insert_mode_keeps_the_end_of_line_column() {
        let text = vec!["abc"; 40].join("\n");
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("A<PageDown>");
        assert_eq!(line_col(&text, ed.cursor()), (24, 3), "column 3 is the end of \"abc\"");
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("$<PageDown>");
        assert_eq!(line_col(&text, ed.cursor()), (24, 2), "normal mode stops on the last char");
    }

    #[test]
    fn page_down_on_the_last_line_in_insert_mode_stays_put() {
        let mut ed = EditorCore::new("abc");
        ed.apply_keys("A<PageDown>");
        assert_eq!(ed.cursor(), 3, "still at the end of the line");
    }

    /// Insert mode binds <C-d> to something other than a scroll (modalkit
    /// leaves insert); only the page keys scroll there.
    #[test]
    fn ctrl_d_in_insert_mode_is_not_a_scroll() {
        let text = numbered_lines(100);
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("A<C-d>");
        assert_eq!(line_col(&text, ed.cursor()).0, 0);
    }

    /// vim does not take a scroll key as a motion: `d<C-f>` cancels the
    /// operator, deletes nothing, and leaves nothing pending.
    #[test]
    fn a_scroll_key_cancels_a_pending_operator() {
        let text = numbered_lines(100);
        for keys in ["d<C-f>", "d<PageDown>", "y<C-d>", "c<PageDown>"] {
            let mut ed = EditorCore::new(&text);
            let ops = ed.apply_keys(keys);
            assert!(ops.is_empty(), "{keys}: no edit");
            assert_eq!(ed.text(), text, "{keys}: buffer unchanged");
            assert_eq!(ed.cursor(), 0, "{keys}: cursor unchanged");
            assert_eq!(ed.mode(), None, "{keys}: back in normal mode");
            // The next key is an ordinary command, not an operator's motion.
            ed.apply_keys("x");
            assert_eq!(ed.text(), text[1..], "{keys}: x deletes one char");
        }
    }

    #[test]
    fn a_count_multiplies_the_page() {
        let text = numbered_lines(100);
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("3<C-d>");
        assert_eq!(line_col(&text, ed.cursor()).0, 36, "3 half pages");
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("3<PageDown>");
        assert_eq!(line_col(&text, ed.cursor()).0, 72, "3 pages");
    }

    #[test]
    fn page_move_in_visual_mode_extends_the_selection() {
        let text = numbered_lines(100);
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("v<PageDown>");
        assert_eq!(ed.mode().as_deref(), Some("-- VISUAL --"));
        let sel = ed.selection().expect("the selection survives the move");
        let cursor = ed.cursor();
        assert_eq!(line_col(&text, cursor).0, 24);
        assert_eq!(sel.spans, vec![0..cursor + 1], "from the anchor to the cursor");
        ed.apply_keys("<C-u>");
        let sel = ed.selection().expect("still selecting");
        assert_eq!(sel.spans, vec![0..ed.cursor() + 1], "the selection follows back up");
        ed.apply_keys("<PageDown>");
        let end = ed.cursor();
        ed.apply_keys("d");
        assert_eq!(ed.text(), text[end + 1..], "d deletes the whole selected span");
    }

    #[test]
    fn page_control_keys_move_the_cursor() {
        let text = numbered_lines(100);
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("<C-f>");
        assert_eq!(line_col(&text, ed.cursor()).0, 24, "<C-f> is a page down");
        ed.apply_keys("<C-b>");
        assert_eq!(line_col(&text, ed.cursor()).0, 0, "<C-b> is a page up");
        ed.apply_keys("<C-d><C-d><C-u>");
        assert_eq!(line_col(&text, ed.cursor()).0, 12, "<C-u> is half a page up");
    }

    /// An unterminated `<` swallows the rest of the batch, including the
    /// `<Esc>` that would leave insert mode.
    #[test]
    fn an_unterminated_less_than_drops_the_rest_of_the_batch() {
        let mut ed = EditorCore::new("");
        ed.apply_keys("i<Left b<Esc>");
        assert_eq!(ed.text(), "", "the `b` after the `<` never arrives");
        assert_eq!(ed.mode().as_deref(), Some("-- INSERT --"), "the `<Esc>` is dropped too");
    }

    /// The scroll page is private to the page keys: modalkit sees no window,
    /// so `L` does not jump a window's height.
    #[test]
    fn window_relative_motions_see_no_window() {
        let text = numbered_lines(100);
        for keys in ["L", "H", "M"] {
            let mut ed = EditorCore::new(&text);
            ed.apply_keys(keys);
            assert_eq!(line_col(&text, ed.cursor()).0, 0, "{keys}");
        }
    }

    #[test]
    fn arrow_tokens_move_the_cursor() {
        let mut ed = EditorCore::new("abc\ndef");
        ed.apply_keys("<Right><Right>");
        assert_eq!(ed.cursor(), 2);
        ed.apply_keys("<Down>");
        assert_eq!(ed.cursor(), 6);
        ed.apply_keys("<Left>");
        assert_eq!(ed.cursor(), 5);
        ed.apply_keys("<Up>");
        assert_eq!(ed.cursor(), 1);
    }

    #[test]
    fn arrow_tokens_move_in_insert_mode() {
        let mut ed = EditorCore::new("ac");
        ed.apply_keys("A<Left>b<Esc>");
        assert_eq!(ed.text(), "abc");
    }

    #[test]
    fn home_and_end_in_insert_mode() {
        let mut ed = EditorCore::new("bc");
        ed.apply_keys("i<End>d<Home>a<Esc>");
        assert_eq!(ed.text(), "abcd");
    }

    #[test]
    fn home_and_end_in_normal_mode() {
        let mut ed = EditorCore::new("abc");
        ed.apply_keys("<End>");
        assert_eq!(ed.cursor(), 2, "End lands on the last char in normal mode");
        ed.apply_keys("<Home>");
        assert_eq!(ed.cursor(), 0);
    }

    #[test]
    fn page_tokens_move_by_pages() {
        let text = (0..200).map(|n| format!("l{n}")).collect::<Vec<_>>().join("\n");
        let mut ed = EditorCore::new(&text);
        ed.apply_keys("<PageDown>");
        let down = ed.cursor();
        assert_eq!(line_col(&text, down).0, 24, "a page is 24 lines");
        ed.apply_keys("<PageUp>");
        assert_eq!(ed.cursor(), 0, "PageUp returns to the top");
        ed.apply_keys("<C-d>");
        assert_eq!(line_col(&text, ed.cursor()).0, 12, "<C-d> is half a page");
    }

    #[test]
    fn del_deletes_under_the_cursor_in_normal_mode() {
        let mut ed = EditorCore::new("abc");
        ed.apply_keys("<Del>");
        assert_eq!(ed.text(), "bc");
    }

    #[test]
    fn del_deletes_under_the_cursor_in_insert_mode() {
        let mut ed = EditorCore::new("abc");
        ed.apply_keys("i<Del>X<Esc>");
        assert_eq!(ed.text(), "Xbc");
        let mut ed = EditorCore::new("abc");
        ed.apply_keys("i<Delete>X<Esc>");
        assert_eq!(ed.text(), "Xbc", "<Delete> is an alias");
    }

    /// Uppercase arrives from crossterm with SHIFT set; `TerminalKey` folds
    /// that back to a bare uppercase char, so `A` still means append.
    #[test]
    fn apply_key_event_folds_the_shift_modifier() {
        let mut ed = EditorCore::new("ab");
        ed.apply_key_event(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        ed.apply_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(ed.text(), "abc");
        assert_eq!(ed.mode().as_deref(), Some("-- INSERT --"));
    }

    /// One key is one batch, and `<Esc>` reaches the machine as a key event.
    #[test]
    fn apply_key_event_reports_the_ops_one_key_at_a_time() {
        let mut ed = EditorCore::new("");
        assert!(ed.apply_key_event(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)).is_empty());
        let ops = ed.apply_key_event(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(ops, vec![EditOp { offset: 0, insert: "h".into(), delete: 0 }]);
        ed.apply_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(ed.mode(), None, "Esc leaves insert mode");
    }

    #[test]
    fn diff_op_handles_utf8_chars() {
        // café → cafés: insert one char after the multibyte é. Char-indexed
        // offset must be 4, not a byte offset.
        let op = diff_op("café", "cafés").unwrap();
        assert_eq!(op, EditOp { offset: 4, insert: "s".into(), delete: 0 });
    }

    // ── Visual-mode selection ────────────────────────────────────────────────
    //
    // `selection()` reads modalkit's own anchor + cursor; spans are half-open
    // char ranges a renderer highlights as-is.

    fn spans(ed: &mut EditorCore) -> Option<(SelectionShape, Vec<std::ops::Range<usize>>)> {
        ed.selection().map(|s| (s.shape, s.spans))
    }

    #[test]
    fn no_selection_in_normal_or_insert_mode() {
        let mut ed = EditorCore::new("hello world");
        assert_eq!(ed.selection(), None, "a fresh editor selects nothing");
        ed.apply_keys("w");
        assert_eq!(ed.selection(), None);
        ed.apply_keys("ix");
        assert_eq!(ed.selection(), None, "insert mode selects nothing");
    }

    #[test]
    fn charwise_selection_includes_both_ends() {
        let mut ed = EditorCore::new("hello world");
        ed.apply_keys("v");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![0..1])), "v alone selects the cursor char");
        ed.apply_keys("e");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![0..5])), "`ve` covers `hello`");
        ed.apply_keys("w");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![0..7])), "`w` extends onto `w` of world");
    }

    #[test]
    fn charwise_selection_spans_a_line_break() {
        let mut ed = EditorCore::new("ab\ncd");
        ed.apply_keys("lvj");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![1..5])), "`b\\nc` plus `d` under the cursor");
    }

    #[test]
    fn selection_is_sorted_when_the_anchor_is_after_the_cursor() {
        let mut ed = EditorCore::new("hello world");
        ed.apply_keys("$vb");
        assert_eq!(ed.cursor(), 6, "the cursor moved back to `world`");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![6..11])));
    }

    #[test]
    fn linewise_selection_covers_whole_lines_and_their_breaks() {
        let mut ed = EditorCore::new("one\ntwo\nthree");
        ed.apply_keys("lV");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Linewise, vec![0..4])), "line one and its break");
        ed.apply_keys("j");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Linewise, vec![0..8])));
        ed.apply_keys("j");
        assert_eq!(
            spans(&mut ed),
            Some((SelectionShape::Linewise, vec![0..13])),
            "the last line has no break; the span stops at the text end"
        );
    }

    #[test]
    fn blockwise_selection_is_one_span_per_line() {
        let mut ed = EditorCore::new("abcd\nx\nefgh");
        ed.apply_keys("l<C-v>jjl");
        assert_eq!(
            spans(&mut ed),
            Some((SelectionShape::Blockwise, vec![1..3, 8..10])),
            "columns 1..=2 on lines one and three; line two is too short to reach column 1"
        );
    }

    #[test]
    fn escape_and_an_operator_clear_the_selection() {
        let mut ed = EditorCore::new("hello world");
        ed.apply_keys("ve<Esc>");
        assert_eq!(ed.selection(), None, "Esc leaves visual mode");
        ed.apply_keys("vey");
        assert_eq!(ed.selection(), None, "an operator ends visual mode");
        ed.apply_keys("vev");
        assert_eq!(ed.selection(), None, "a second v toggles visual mode off");
    }

    /// A peer edit shifts the anchor and the cursor the same way, so the
    /// selection keeps covering the same text.
    #[test]
    fn remote_text_shifts_the_selection_with_its_text() {
        let mut ed = EditorCore::new("hello world");
        ed.apply_keys("wve");
        assert_eq!(spans(&mut ed), Some((SelectionShape::Charwise, vec![6..11])));
        assert!(ed.apply_remote_text(">> hello world"));
        assert_eq!(
            spans(&mut ed),
            Some((SelectionShape::Charwise, vec![9..14])),
            "an insert before the selection shifts both ends"
        );
        assert_eq!(ed.mode().as_deref(), Some("-- VISUAL --"), "the merge keeps visual mode");
        assert!(ed.apply_remote_text(">> hello"));
        assert_eq!(
            spans(&mut ed),
            Some((SelectionShape::Charwise, vec![8..8])),
            "a delete under the selection collapses it to the text end, in bounds"
        );
    }
}
