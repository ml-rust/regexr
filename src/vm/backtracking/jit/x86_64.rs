//! x86-64 code generation for backtracking JIT.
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
//! # Register Allocation
//!
//! | Register | Purpose |
//! |----------|---------|
//! | rdi | Input base pointer |
//! | rsi | Input length |
//! | rcx | Current position in input |
//! | rbx | Top of the undo stack |
//! | r12 | Slot base pointer |
//! | r13 | Start position for current match attempt |
//! | r15 | Where the innermost scanned run began |
//! | rax, rdx, r8-r11, r14 | Scratch |

use crate::error::{Error, ErrorKind, Result};
use crate::literal::ByteSet;

use dynasmrt::{dynasm, DynasmApi, DynasmLabelApi};

use super::super::shared::Op;
use super::super::BacktrackingVm;
use super::jit::{
    byte_table, word_table, MatchFn, BUDGET_EXHAUSTED, MATCHED, NO_MATCH, STACK_EXHAUSTED,
};

/// Size of the frame below `rbp`: the undo stack, then the step budget.
/// The extra eight bytes keep `rsp` 16-byte aligned.
const FRAME: i32 = PAGES * 4096 + 8;
/// Pages of undo stack.
const PAGES: i32 = 4;
/// Size of one undo entry.
const ENTRY: i32 = 24;
/// Room an entry needs: itself, and the step budget above the stack.
const ROOM: i32 = ENTRY + 8;

/// The backtracking JIT compiler.
pub(super) struct BacktrackingCompiler<'a> {
    /// The assembler.
    asm: dynasmrt::x64::Assembler,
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
    /// Leaves with the result in `rax`.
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
        let mut asm = dynasmrt::x64::Assembler::new().map_err(|e| {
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
            dynasm!(self.asm ; .arch x64 ; =>here);
            self.emit_op(pc as u32, op)?;
        }
        self.emit_stubs();
        self.emit_exits();
        for (label, set) in std::mem::take(&mut self.tables) {
            dynasm!(self.asm ; .arch x64 ; =>label ; .bytes set);
        }

        // `Assembler::finalize` panics if committing the final chunk fails; its
        // own docs say to commit first.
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
        #[cfg(target_os = "windows")]
        dynasm!(self.asm ; .arch x64 ; push rdi ; push rsi);
        dynasm!(self.asm
            ; .arch x64
            ; push rbx
            ; push r12
            ; push r13
            ; push r14
            ; push r15
            ; push rbp
            ; mov rbp, rsp
        );
        // Touch each page on the way down: a guard page only grows the stack
        // when it is hit in order.
        for _ in 0..PAGES {
            dynasm!(self.asm ; .arch x64 ; sub rsp, 4096 ; mov QWORD [rsp], 0);
        }
        dynasm!(self.asm ; .arch x64 ; sub rsp, FRAME - PAGES * 4096);
        #[cfg(target_os = "windows")]
        dynasm!(self.asm
            ; .arch x64
            ; mov rdi, rcx
            ; mov rsi, rdx
            ; mov r12, r8
            ; mov QWORD [rbp - 8], r9
        );
        #[cfg(not(target_os = "windows"))]
        dynasm!(self.asm
            ; .arch x64
            ; mov r12, rdx
            ; mov QWORD [rbp - 8], rcx
        );

        let table = self.table(*self.vm.first_bytes);
        let next_start = self.next_start;
        dynasm!(self.asm
            ; .arch x64
            // The caller leaves the first start position in slot 0.
            ; mov r13, QWORD [r12]
            ; lea rax, [=>next_start]
            ; mov QWORD [rbp - FRAME], rax
            ; attempt:
        );
        dynasm!(self.asm
            ; .arch x64
            ; lea rax, [=>table]
            ; scan:
            // A start at the end of the input reads no byte; leave it to the
            // attempt, which is where an empty match is decided.
            ; cmp r13, rsi
            ; jae >scanned
            ; movzx ecx, BYTE [rdi + r13]
            ; cmp BYTE [rax + rcx], 0
            ; jne >scanned
            ; inc r13
            ; jmp <scan
            ; scanned:
        );
        // A failed attempt has undone what the next one could read, so only
        // group 0 is left to set.
        dynasm!(self.asm
            ; .arch x64
            ; mov rcx, r13
            ; mov QWORD [r12], r13
            ; lea rbx, [rbp - FRAME + ENTRY]
            ; jmp >go
            ; =>next_start
            ; inc r13
            ; cmp r13, rsi
            ; jbe <attempt
            ; mov rax, NO_MATCH as i32
            ; jmp =>self.epilogue
            ; go:
        );
    }

    /// Stops the search when the undo stack has no room for another entry.
    fn emit_room(&mut self) {
        dynasm!(self.asm
            ; .arch x64
            ; lea rax, [rbx + ROOM]
            ; cmp rax, rbp
            ; ja =>self.stack_exhausted
        );
    }

    /// Pushes a choice point that resumes at instruction `target`, at this
    /// position and with this run start.
    fn emit_choice(&mut self, target: u32) {
        let stub = self.asm.new_dynamic_label();
        self.stubs.push((stub, target));
        self.choices = true;
        dynasm!(self.asm
            ; .arch x64
            ; sub QWORD [rbp - 8], 1
            ; jb =>self.budget_exhausted
        );
        self.emit_room();
        dynasm!(self.asm
            ; .arch x64
            ; lea rax, [=>stub]
            ; mov QWORD [rbx], rax
            ; mov QWORD [rbx + 8], rcx
            ; mov QWORD [rbx + 16], r15
            ; add rbx, ENTRY
        );
    }

    /// Remembers what the slot at byte `offset` holds. Leaves its address in
    /// `r8`.
    fn emit_remember(&mut self, offset: i32) {
        if !self.choices {
            dynasm!(self.asm ; .arch x64 ; lea r8, [r12 + offset]);
            return;
        }
        self.emit_room();
        dynasm!(self.asm
            ; .arch x64
            ; lea r8, [r12 + offset]
            ; mov r9, QWORD [r8]
            ; lea rax, [=>self.undo]
            ; mov QWORD [rbx], rax
            ; mov QWORD [rbx + 8], r8
            ; mov QWORD [rbx + 16], r9
            ; add rbx, ENTRY
        );
    }

    /// Byte offset of a slot.
    fn slot(&self, slot: u32) -> Result<i32> {
        i32::try_from(u64::from(slot) * 8)
            .map_err(|_| Error::new(ErrorKind::Jit("too many slots".to_string()), ""))
    }

    /// Byte offset of a progress register. They follow the slots.
    fn register(&self, reg: u32) -> Result<i32> {
        self.slot(self.vm.slot_count() as u32 + reg)
    }

    /// Consumes one byte of `ranges`, or one byte outside them when `negated`.
    fn emit_ranges(&mut self, ranges: &[(u8, u8)], negated: bool) {
        let member = self.asm.new_dynamic_label();
        let member_goes = if negated { self.backtrack } else { member };
        dynasm!(self.asm
            ; .arch x64
            ; cmp rcx, rsi
            ; jae =>self.backtrack
            ; movzx eax, BYTE [rdi + rcx]
        );
        for &(lo, hi) in ranges {
            if lo > hi {
                continue;
            }
            dynasm!(self.asm
                ; .arch x64
                ; lea edx, [rax - i32::from(lo)]
                ; cmp edx, i32::from(hi - lo)
                ; jbe =>member_goes
            );
        }
        if !negated {
            dynasm!(self.asm ; .arch x64 ; jmp =>self.backtrack);
        }
        dynasm!(self.asm ; .arch x64 ; =>member ; inc rcx);
    }

    /// Jumps to `target` when the next byte is missing or not in `table`.
    fn emit_unless_member(&mut self, set: ByteSet, target: dynasmrt::DynamicLabel) {
        let table = self.table(set);
        dynasm!(self.asm
            ; .arch x64
            ; cmp rcx, rsi
            ; jae =>target
            ; movzx eax, BYTE [rdi + rcx]
            ; lea r14, [=>table]
            ; cmp BYTE [r14 + rax], 0
            ; je =>target
        );
    }

    /// Leaves in `eax` and `edx` whether the bytes before and after the position
    /// are word bytes.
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
            ; .arch x64
            ; lea r14, [=>words]
            ; xor eax, eax
            ; xor edx, edx
            ; test rcx, rcx
            ; jz >first
            ; movzx eax, BYTE [rdi + rcx - 1]
            ; movzx eax, BYTE [r14 + rax]
            ; first:
            ; cmp rcx, rsi
            ; jae >last
            ; movzx edx, BYTE [rdi + rcx]
            ; movzx edx, BYTE [r14 + rdx]
            ; last:
            ; cmp eax, edx
        );
    }

    /// Emits instruction `pc`, which is `op`.
    fn emit_op(&mut self, pc: u32, op: &Op) -> Result<()> {
        let backtrack = self.backtrack;
        match *op {
            Op::Fail => dynasm!(self.asm ; .arch x64 ; jmp =>backtrack),

            Op::Byte(byte) => dynasm!(self.asm
                ; .arch x64
                ; cmp rcx, rsi
                ; jae =>backtrack
                ; cmp BYTE [rdi + rcx], byte as i8
                ; jne =>backtrack
                ; inc rcx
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
                dynasm!(self.asm ; .arch x64 ; inc rcx);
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
                    ; .arch x64
                    ; mov r15, rcx
                    ; lea r14, [=>table]
                    ; scan:
                    ; cmp rcx, rsi
                    ; jae >scanned
                    ; movzx eax, BYTE [rdi + rcx]
                    ; cmp BYTE [r14 + rax], 0
                    ; je >scanned
                    ; inc rcx
                    ; jmp <scan
                    ; scanned:
                );
                self.emit_choice(retry);
            }

            Op::RunRetry => {
                dynasm!(self.asm
                    ; .arch x64
                    ; cmp rcx, r15
                    ; jbe =>backtrack
                    ; dec rcx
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
                dynasm!(self.asm ; .arch x64 ; jmp =>target);
            }

            Op::Save(slot) => {
                let offset = self.slot(slot)?;
                self.emit_remember(offset);
                dynasm!(self.asm ; .arch x64 ; mov QWORD [r8], rcx);
            }

            Op::Close { group, open } => {
                let (start, open) = (self.slot(group * 2)?, self.slot(open)?);
                self.emit_remember(start);
                dynasm!(self.asm
                    ; .arch x64
                    ; mov r9, QWORD [r12 + open]
                    ; mov QWORD [r8], r9
                );
                self.emit_remember(start + 8);
                dynasm!(self.asm ; .arch x64 ; mov QWORD [r8], rcx);
            }

            Op::MarkPos(reg) => {
                let offset = self.register(reg)?;
                self.emit_remember(offset);
                dynasm!(self.asm ; .arch x64 ; mov QWORD [r8], rcx);
            }

            Op::AssertProgress(reg) => {
                let offset = self.register(reg)?;
                dynasm!(self.asm
                    ; .arch x64
                    ; cmp rcx, QWORD [r12 + offset]
                    ; je =>backtrack
                );
            }

            Op::Match => dynasm!(self.asm
                ; .arch x64
                ; mov QWORD [r12 + 8], rcx
                ; mov rax, MATCHED as i32
                ; jmp =>self.epilogue
            ),

            Op::StartAnchor => dynasm!(self.asm
                ; .arch x64
                ; test rcx, rcx
                ; jnz =>backtrack
            ),

            Op::StartLineAnchor => dynasm!(self.asm
                ; .arch x64
                ; test rcx, rcx
                ; jz >ok
                ; cmp BYTE [rdi + rcx - 1], b'\n' as i8
                ; jne =>backtrack
                ; ok:
            ),

            // The end, or immediately before a trailing newline.
            Op::EndAnchor => dynasm!(self.asm
                ; .arch x64
                ; cmp rcx, rsi
                ; je >ok
                ; lea rax, [rcx + 1]
                ; cmp rax, rsi
                ; jne =>backtrack
                ; cmp BYTE [rdi + rcx], b'\n' as i8
                ; jne =>backtrack
                ; ok:
            ),

            Op::EndLineAnchor => dynasm!(self.asm
                ; .arch x64
                ; cmp rcx, rsi
                ; je >ok
                ; cmp BYTE [rdi + rcx], b'\n' as i8
                ; jne =>backtrack
                ; ok:
            ),

            Op::WordBoundary => {
                self.emit_word_sides();
                dynasm!(self.asm ; .arch x64 ; je =>backtrack);
            }
            Op::NotWordBoundary => {
                self.emit_word_sides();
                dynasm!(self.asm ; .arch x64 ; jne =>backtrack);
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
                let start = self.slot(group * 2)?;
                dynasm!(self.asm
                    ; .arch x64
                    ; mov r8, QWORD [r12 + start]
                    ; mov r9, QWORD [r12 + start + 8]
                    // An unset group has -1 in both.
                    ; test r8, r8
                    ; js =>backtrack
                    ; sub r9, r8                // r9 = captured length
                    ; jb =>backtrack
                    ; mov rax, rsi
                    ; sub rax, rcx
                    ; cmp r9, rax
                    ; ja =>backtrack            // longer than what is left
                    ; add r8, rdi               // r8 = captured text
                    ; lea r10, [rdi + rcx]      // r10 = here
                    ; add rcx, r9
                    ; compare:
                    ; sub r9, 1
                    ; jb >same
                    ; movzx eax, BYTE [r8 + r9]
                    ; cmp al, BYTE [r10 + r9]
                    ; je <compare
                    ; jmp =>backtrack
                    ; same:
                );
            }
        }
        Ok(())
    }

    /// The code entries on the undo stack point at.
    fn emit_stubs(&mut self) {
        dynasm!(self.asm
            ; .arch x64
            ; =>self.undo
            ; mov rax, QWORD [rbx + 8]
            ; mov r8, QWORD [rbx + 16]
            ; mov QWORD [rax], r8
            ; =>self.backtrack
            ; sub rbx, ENTRY
            ; jmp QWORD [rbx]
        );
        for (stub, target) in std::mem::take(&mut self.stubs) {
            let target = self.ops[target as usize];
            dynasm!(self.asm
                ; .arch x64
                ; =>stub
                ; mov rcx, QWORD [rbx + 8]
                ; mov r15, QWORD [rbx + 16]
                ; jmp =>target
            );
        }
    }

    fn emit_exits(&mut self) {
        dynasm!(self.asm
            ; .arch x64
            ; =>self.stack_exhausted
            ; mov rax, STACK_EXHAUSTED as i32
            ; jmp =>self.epilogue
            ; =>self.budget_exhausted
            ; mov rax, BUDGET_EXHAUSTED as i32
            ; =>self.epilogue
            ; mov rsp, rbp
            ; pop rbp
            ; pop r15
            ; pop r14
            ; pop r13
            ; pop r12
            ; pop rbx
        );
        #[cfg(target_os = "windows")]
        dynasm!(self.asm ; .arch x64 ; pop rsi ; pop rdi);
        dynasm!(self.asm ; .arch x64 ; ret);
    }
}
