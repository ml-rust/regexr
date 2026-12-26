//! AArch64 (ARM64) code generation for backtracking JIT.
//!
//! Translates the interpreter's program ([`Op`]) one instruction at a time, so
//! the two backends cannot disagree about what a pattern means: what is left to
//! this module is only how each instruction is carried out.
//!
//! # The undo stack
//!
//! Everything a search may have to take back lives on one stack of 24-byte
//! entries that grows up inside a fixed native frame. Each entry starts with
//! the address that takes it back:
//!
//! | Entry | `+0` | `+8` | `+16` |
//! |-------|------|------|-------|
//! | Choice point | resume stub | position | run start |
//! | Overwritten slot | undo stub | slot address | old value |
//! | Bottom | next start position | | |
//!
//! Backtracking pops one entry and jumps to it. An undo stub puts the value back
//! and pops the next, so by the time a choice point resumes, every slot written
//! since it was pushed holds what it held then.
//!
//! # Register Allocation (AAPCS64)
//!
//! Everything lives in caller-saved registers: the code calls nothing.
//!
//! | Register | Purpose |
//! |----------|---------|
//! | x0 | Input base pointer |
//! | x1 | Input length |
//! | x2 | Slot base pointer |
//! | x3 | Step budget |
//! | x4 | Current position in input |
//! | x5 | Start position for current match attempt |
//! | x6 | Where the innermost scanned run began |
//! | x7 | Top of the undo stack |
//! | x8 | End of the undo stack |
//! | x9-x15 | Scratch |

use crate::error::{Error, ErrorKind, Result};
use crate::literal::ByteSet;

use dynasmrt::{dynasm, DynasmApi, DynasmLabelApi};

use super::super::shared::Op;
use super::super::BacktrackingVm;
use super::jit::{
    byte_table, word_table, MatchFn, BUDGET_EXHAUSTED, MATCHED, NO_MATCH, STACK_EXHAUSTED,
};

/// Size of the undo stack, in units of 4096 bytes.
const PAGES: u32 = 4;
/// Size of one undo entry.
const ENTRY: u32 = 24;

// The results are emitted as `movn` literals (`movn xN, k` yields `!k`), so they
// cannot reference the constants directly. Pin them.
const _: () =
    assert!(MATCHED == 0 && NO_MATCH == -1 && STACK_EXHAUSTED == -2 && BUDGET_EXHAUSTED == -3);

/// The backtracking JIT compiler.
pub(super) struct BacktrackingCompiler<'a> {
    /// The assembler.
    asm: dynasmrt::aarch64::Assembler,
    /// The program to translate.
    vm: &'a BacktrackingVm,
    /// Where each instruction begins.
    ops: Vec<dynasmrt::DynamicLabel>,
    /// Pops the undo stack.
    backtrack: dynasmrt::DynamicLabel,
    /// Puts an overwritten slot back.
    undo: dynasmrt::DynamicLabel,
    /// Moves on to the next start position.
    next_start: dynasmrt::DynamicLabel,
    /// Returns [`STACK_EXHAUSTED`].
    stack_exhausted: dynasmrt::DynamicLabel,
    /// Returns [`BUDGET_EXHAUSTED`].
    budget_exhausted: dynasmrt::DynamicLabel,
    /// Leaves with the result in `x9`.
    epilogue: dynasmrt::DynamicLabel,
    /// Resume stubs to emit: the stub and the instruction it goes to.
    stubs: Vec<(dynasmrt::DynamicLabel, u32)>,
    /// Membership tables to emit as data once the code is complete.
    tables: Vec<(dynasmrt::DynamicLabel, ByteSet)>,
    /// Whether a choice point can be on the stack here. Until the first one, no
    /// written slot has to be put back: a failed attempt moves on to the next
    /// start, which runs the same instructions and writes the same slots again.
    choices: bool,
    /// The table of word bytes, once something needs it.
    words: Option<dynasmrt::DynamicLabel>,
}

impl<'a> BacktrackingCompiler<'a> {
    pub(super) fn new(vm: &'a BacktrackingVm) -> Result<Self> {
        let mut asm = dynasmrt::aarch64::Assembler::new().map_err(|e| {
            Error::new(
                ErrorKind::Jit(format!("Failed to create assembler: {e:?}")),
                "",
            )
        })?;
        Ok(Self {
            ops: vm.code.iter().map(|_| asm.new_dynamic_label()).collect(),
            backtrack: asm.new_dynamic_label(),
            undo: asm.new_dynamic_label(),
            next_start: asm.new_dynamic_label(),
            stack_exhausted: asm.new_dynamic_label(),
            budget_exhausted: asm.new_dynamic_label(),
            epilogue: asm.new_dynamic_label(),
            stubs: Vec::new(),
            tables: Vec::new(),
            choices: false,
            words: None,
            asm,
            vm,
        })
    }

    pub(super) fn compile(mut self) -> Result<(dynasmrt::ExecutableBuffer, MatchFn)> {
        let entry = self.asm.offset();
        self.emit_search();
        let vm = self.vm;
        for (pc, op) in vm.code.iter().enumerate() {
            let here = self.ops[pc];
            dynasm!(self.asm ; .arch aarch64 ; =>here);
            self.emit_op(pc as u32, op)?;
        }
        self.emit_stubs();
        self.emit_exits();
        for (label, set) in std::mem::take(&mut self.tables) {
            dynasm!(self.asm ; .arch aarch64 ; =>label ; .bytes set);
        }

        // `Assembler::finalize` panics if committing the final chunk fails; its
        // own docs say to commit first. An out-of-range branch surfaces here (a
        // conditional branch spans only ±1 MB) and must refuse the JIT rather
        // than abort the process.
        self.asm.commit().map_err(|e| {
            Error::new(
                ErrorKind::Jit(format!("Failed to commit JIT code: {e:?}")),
                "",
            )
        })?;
        let code = self
            .asm
            .finalize()
            .map_err(|e| Error::new(ErrorKind::Jit(format!("Failed to finalize: {e:?}")), ""))?;
        // SAFETY: `entry` is where `emit_search` began the function, and its
        // prologue and epilogue follow the convention `MatchFn` names.
        let match_fn = unsafe { std::mem::transmute::<*const u8, MatchFn>(code.ptr(entry)) };
        Ok((code, match_fn))
    }

    fn table(&mut self, set: ByteSet) -> dynasmrt::DynamicLabel {
        let label = self.asm.new_dynamic_label();
        self.tables.push((label, set));
        label
    }

    /// The prologue and the loop over start positions.
    fn emit_search(&mut self) {
        // Touch each page on the way down: a guard page only grows the stack
        // when it is hit in order.
        for _ in 0..PAGES {
            dynasm!(self.asm ; .arch aarch64 ; sub sp, sp, #1, lsl #12 ; str xzr, [sp]);
        }
        let table = self.table(*self.vm.first_bytes);
        let next_start = self.next_start;
        dynasm!(self.asm
            ; .arch aarch64
            // The caller leaves the first start position in slot 0.
            ; ldr x5, [x2]
            ; adr x9, =>next_start
            ; str x9, [sp]
            ; add x8, sp, #PAGES, lsl #12
            ; attempt:
        );
        dynasm!(self.asm
            ; .arch aarch64
            ; adr x9, =>table
            ; scan:
            // A start at the end of the input reads no byte; leave it to the
            // attempt, which is where an empty match is decided.
            ; cmp x5, x1
            ; b.hs >scanned
            ; ldrb w10, [x0, x5]
            ; ldrb w10, [x9, x10]
            ; cbnz w10, >scanned
            ; add x5, x5, #1
            ; b <scan
            ; scanned:
        );
        // A failed attempt has undone what the next one could read, so only
        // group 0 is left to set.
        dynasm!(self.asm
            ; .arch aarch64
            ; mov x4, x5
            ; str x5, [x2]
            ; add x7, sp, #ENTRY
            ; b >go
            ; =>next_start
            ; add x5, x5, #1
            ; cmp x5, x1
            ; b.ls <attempt
            ; movn x9, 0                    // NO_MATCH
            ; b =>self.epilogue
            ; go:
        );
    }

    /// Stops the search when the undo stack has no room for another entry.
    /// Leaves the new top in `x9`.
    fn emit_room(&mut self) {
        dynasm!(self.asm
            ; .arch aarch64
            ; add x9, x7, #ENTRY
            ; cmp x9, x8
            ; b.hi =>self.stack_exhausted
        );
    }

    /// Pushes a choice point that resumes at instruction `target`, at this
    /// position and with this run start.
    fn emit_choice(&mut self, target: u32) {
        let stub = self.asm.new_dynamic_label();
        self.stubs.push((stub, target));
        self.choices = true;
        dynasm!(self.asm
            ; .arch aarch64
            ; cbz x3, =>self.budget_exhausted
            ; sub x3, x3, #1
        );
        self.emit_room();
        dynasm!(self.asm
            ; .arch aarch64
            ; adr x10, =>stub
            ; stp x10, x4, [x7]
            ; str x6, [x7, #16]
            ; mov x7, x9
        );
    }

    /// Remembers what `slot` holds. Leaves its address in `x11`.
    fn emit_remember(&mut self, slot: u32) {
        self.emit_slot_address(slot);
        if !self.choices {
            return;
        }
        self.emit_room();
        dynasm!(self.asm
            ; .arch aarch64
            ; ldr x12, [x11]
            ; adr x10, =>self.undo
            ; stp x10, x11, [x7]
            ; str x12, [x7, #16]
            ; mov x7, x9
        );
    }

    /// Leaves the address of `slot` in `x11`.
    fn emit_slot_address(&mut self, slot: u32) {
        let offset = u64::from(slot) * 8;
        dynasm!(self.asm ; .arch aarch64 ; mov x11, offset ; add x11, x2, x11);
    }

    /// The slot behind a progress register. They follow the slots.
    fn register(&self, reg: u32) -> u32 {
        self.vm.slot_count() as u32 + reg
    }

    /// Consumes one byte of `ranges`, or one byte outside them when `negated`.
    fn emit_ranges(&mut self, ranges: &[(u8, u8)], negated: bool) {
        let member = self.asm.new_dynamic_label();
        let member_goes = if negated { self.backtrack } else { member };
        dynasm!(self.asm
            ; .arch aarch64
            ; cmp x4, x1
            ; b.hs =>self.backtrack
            ; ldrb w9, [x0, x4]
        );
        for &(lo, hi) in ranges {
            if lo > hi {
                continue;
            }
            dynasm!(self.asm
                ; .arch aarch64
                ; sub w10, w9, #u32::from(lo)
                ; cmp w10, #u32::from(hi - lo)
                ; b.ls =>member_goes
            );
        }
        if !negated {
            dynasm!(self.asm ; .arch aarch64 ; b =>self.backtrack);
        }
        dynasm!(self.asm ; .arch aarch64 ; =>member ; add x4, x4, #1);
    }

    /// Jumps to `target` when the next byte is missing or not in `set`.
    fn emit_unless_member(&mut self, set: ByteSet, target: dynasmrt::DynamicLabel) {
        let table = self.table(set);
        dynasm!(self.asm
            ; .arch aarch64
            ; cmp x4, x1
            ; b.hs =>target
            ; ldrb w9, [x0, x4]
            ; adr x10, =>table
            ; ldrb w9, [x10, x9]
            ; cbz w9, =>target
        );
    }

    /// Compares whether the bytes before and after the position are word bytes.
    fn emit_word_sides(&mut self) {
        let words = match self.words {
            Some(words) => words,
            None => {
                let words = self.table(word_table());
                self.words = Some(words);
                words
            }
        };
        dynasm!(self.asm
            ; .arch aarch64
            ; adr x10, =>words
            ; mov w9, wzr
            ; mov w11, wzr
            ; cbz x4, >first
            ; sub x9, x4, #1
            ; ldrb w9, [x0, x9]
            ; ldrb w9, [x10, x9]
            ; first:
            ; cmp x4, x1
            ; b.hs >last
            ; ldrb w11, [x0, x4]
            ; ldrb w11, [x10, x11]
            ; last:
            ; cmp w9, w11
        );
    }

    /// Emits instruction `pc`, which is `op`.
    fn emit_op(&mut self, pc: u32, op: &Op) -> Result<()> {
        let backtrack = self.backtrack;
        match *op {
            Op::Fail => dynasm!(self.asm ; .arch aarch64 ; b =>backtrack),

            Op::Byte(byte) => dynasm!(self.asm
                ; .arch aarch64
                ; cmp x4, x1
                ; b.hs =>backtrack
                ; ldrb w9, [x0, x4]
                ; cmp w9, #u32::from(byte)
                ; b.ne =>backtrack
                ; add x4, x4, #1
            ),

            Op::ByteRanges { count, ref ranges } => {
                self.emit_ranges(&ranges[..count as usize], false);
            }
            Op::NotByteRanges { count, ref ranges } => {
                self.emit_ranges(&ranges[..count as usize], true);
            }
            Op::ByteClassRef { index, negated } => {
                let set = byte_table(&self.vm.byte_classes[index as usize], negated);
                self.emit_unless_member(set, backtrack);
                dynasm!(self.asm ; .arch aarch64 ; add x4, x4, #1);
            }

            Op::CpRange(..) | Op::NotCpRange(..) | Op::CpClassRef { .. } => {
                return Err(Error::new(
                    ErrorKind::Jit(
                        "Unicode codepoint classes not supported in backtracking JIT".to_string(),
                    ),
                    "",
                ));
            }

            Op::Split(target) => self.emit_choice(target),

            Op::RunScan { class, retry } => {
                let table = self.table(byte_table(&self.vm.byte_classes[class as usize], false));
                dynasm!(self.asm
                    ; .arch aarch64
                    ; mov x6, x4
                    ; adr x10, =>table
                    ; scan:
                    ; cmp x4, x1
                    ; b.hs >scanned
                    ; ldrb w9, [x0, x4]
                    ; ldrb w9, [x10, x9]
                    ; cbz w9, >scanned
                    ; add x4, x4, #1
                    ; b <scan
                    ; scanned:
                );
                self.emit_choice(retry);
            }

            Op::RunRetry => {
                dynasm!(self.asm
                    ; .arch aarch64
                    ; cmp x4, x6
                    ; b.ls =>backtrack
                    ; sub x4, x4, #1
                );
                self.emit_choice(pc);
            }

            Op::JumpUnless { class, target } => {
                let set = byte_table(&self.vm.byte_classes[class as usize], false);
                let target = self.ops[target as usize];
                self.emit_unless_member(set, target);
            }

            Op::Jump(target) => {
                let target = self.ops[target as usize];
                dynasm!(self.asm ; .arch aarch64 ; b =>target);
            }

            Op::Save(slot) => {
                self.emit_remember(slot);
                dynasm!(self.asm ; .arch aarch64 ; str x4, [x11]);
            }

            Op::Close { group, open } => {
                self.emit_slot_address(open);
                dynasm!(self.asm ; .arch aarch64 ; ldr x13, [x11]);
                self.emit_remember(group * 2);
                dynasm!(self.asm ; .arch aarch64 ; str x13, [x11]);
                self.emit_remember(group * 2 + 1);
                dynasm!(self.asm ; .arch aarch64 ; str x4, [x11]);
            }

            Op::MarkPos(reg) => {
                self.emit_remember(self.register(reg));
                dynasm!(self.asm ; .arch aarch64 ; str x4, [x11]);
            }

            Op::AssertProgress(reg) => {
                self.emit_slot_address(self.register(reg));
                dynasm!(self.asm
                    ; .arch aarch64
                    ; ldr x9, [x11]
                    ; cmp x4, x9
                    ; b.eq =>backtrack
                );
            }

            Op::Match => dynasm!(self.asm
                ; .arch aarch64
                ; str x4, [x2, #8]
                ; mov x9, xzr                 // MATCHED
                ; b =>self.epilogue
            ),

            Op::StartAnchor => dynasm!(self.asm ; .arch aarch64 ; cbnz x4, =>backtrack),

            Op::StartLineAnchor => dynasm!(self.asm
                ; .arch aarch64
                ; cbz x4, >ok
                ; sub x9, x4, #1
                ; ldrb w9, [x0, x9]
                ; cmp w9, #0x0a
                ; b.ne =>backtrack
                ; ok:
            ),

            // The end, or immediately before a trailing newline.
            Op::EndAnchor => dynasm!(self.asm
                ; .arch aarch64
                ; cmp x4, x1
                ; b.eq >ok
                ; add x9, x4, #1
                ; cmp x9, x1
                ; b.ne =>backtrack
                ; ldrb w9, [x0, x4]
                ; cmp w9, #0x0a
                ; b.ne =>backtrack
                ; ok:
            ),

            Op::EndLineAnchor => dynasm!(self.asm
                ; .arch aarch64
                ; cmp x4, x1
                ; b.eq >ok
                ; ldrb w9, [x0, x4]
                ; cmp w9, #0x0a
                ; b.ne =>backtrack
                ; ok:
            ),

            Op::WordBoundary => {
                self.emit_word_sides();
                dynasm!(self.asm ; .arch aarch64 ; b.eq =>backtrack);
            }
            Op::NotWordBoundary => {
                self.emit_word_sides();
                dynasm!(self.asm ; .arch aarch64 ; b.ne =>backtrack);
            }

            Op::BackrefFold(_) | Op::LookAhead { .. } | Op::LookBehind { .. } | Op::LookEnd => {
                return Err(Error::new(
                    ErrorKind::Jit(
                        "lookaround or case-insensitive backreference in backtracking JIT"
                            .to_string(),
                    ),
                    "",
                ));
            }

            Op::Backref(group) => {
                self.emit_slot_address(group * 2);
                dynasm!(self.asm
                    ; .arch aarch64
                    ; ldp x9, x10, [x11]
                    // An unset group has -1 in both.
                    ; cmp x9, #0
                    ; b.lt =>backtrack
                    ; subs x10, x10, x9         // x10 = captured length
                    ; b.lo =>backtrack
                    ; sub x11, x1, x4
                    ; cmp x10, x11
                    ; b.hi =>backtrack          // longer than what is left
                    ; add x9, x0, x9            // x9 = captured text
                    ; add x11, x0, x4           // x11 = here
                    ; add x4, x4, x10
                    ; compare:
                    ; cbz x10, >same
                    ; sub x10, x10, #1
                    ; ldrb w12, [x9, x10]
                    ; ldrb w13, [x11, x10]
                    ; cmp w12, w13
                    ; b.eq <compare
                    ; b =>backtrack
                    ; same:
                );
            }
        }
        Ok(())
    }

    /// The code entries on the undo stack point at.
    fn emit_stubs(&mut self) {
        dynasm!(self.asm
            ; .arch aarch64
            ; =>self.undo
            ; ldp x9, x10, [x7, #8]
            ; str x10, [x9]
            ; =>self.backtrack
            ; sub x7, x7, #ENTRY
            ; ldr x9, [x7]
            ; br x9
        );
        for (stub, target) in std::mem::take(&mut self.stubs) {
            let target = self.ops[target as usize];
            dynasm!(self.asm
                ; .arch aarch64
                ; =>stub
                ; ldp x4, x6, [x7, #8]
                ; b =>target
            );
        }
    }

    fn emit_exits(&mut self) {
        dynasm!(self.asm
            ; .arch aarch64
            ; =>self.stack_exhausted
            ; movn x9, 1                    // STACK_EXHAUSTED
            ; b =>self.epilogue
            ; =>self.budget_exhausted
            ; movn x9, 2                    // BUDGET_EXHAUSTED
            ; =>self.epilogue
            ; add sp, sp, #PAGES, lsl #12
            ; mov x0, x9
            ; ret
        );
    }
}
