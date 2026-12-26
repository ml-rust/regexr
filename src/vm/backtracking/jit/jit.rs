//! Backtracking JIT public API.
//!
//! This module contains the BacktrackingJit struct and the public compile function.

use crate::error::{Error, ErrorKind, Result};
use crate::hir::Hir;

use super::super::interpreter::BacktrackingVm;
use super::super::shared::{is_word_byte, BudgetExhausted, CaptureSlots, DEFAULT_BACKTRACK_LIMIT};
use crate::literal::ByteSet;
use crate::nfa::ByteClass;

use dynasmrt::ExecutableBuffer;

/// Why the generated code stopped without an answer.
enum Halt {
    /// Its choice-point stack filled; the interpreter can carry on.
    Retry,
    /// The caller's step budget ran out; nothing else to try.
    Budget,
}

#[cfg(target_arch = "x86_64")]
use super::x86_64::BacktrackingCompiler;

#[cfg(target_arch = "aarch64")]
use super::aarch64::BacktrackingCompiler;

/// The generated search: input, input length, slots, step budget.
///
/// Slot 0 holds the first start position on entry; every other slot is -1.
#[cfg(all(target_arch = "x86_64", target_os = "windows"))]
pub(super) type MatchFn = unsafe extern "win64" fn(*const u8, usize, *mut i64, u64) -> i64;
#[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
pub(super) type MatchFn = unsafe extern "sysv64" fn(*const u8, usize, *mut i64, u64) -> i64;
// ARM64 uses AAPCS64 on all platforms (extern "C")
#[cfg(target_arch = "aarch64")]
pub(super) type MatchFn = unsafe extern "C" fn(*const u8, usize, *mut i64, u64) -> i64;

/// Returned by the generated code after a match.
pub(super) const MATCHED: i64 = 0;

/// Returned by the generated code when no start position matches.
pub(super) const NO_MATCH: i64 = -1;

/// Returned by the generated code when its undo stack filled up.
///
/// The generated code keeps choice points in a fixed stack frame, which a deep
/// enough backtrack will fill. That is not "no match" — the search never
/// finished — so it is reported distinctly and the caller re-runs on the
/// interpreter, whose stack grows with demand.
pub(super) const STACK_EXHAUSTED: i64 = -2;

/// Returned by the generated code when the caller's step budget ran out.
///
/// Every choice point costs one step, so a pattern that explores exponentially
/// many of them stops here. Unlike [`STACK_EXHAUSTED`] there is nothing to
/// retry: the interpreter would spend the same budget on the same search, so
/// this is reported straight to the caller as [`BudgetExhausted`].
pub(super) const BUDGET_EXHAUSTED: i64 = -3;

/// The bytes a class admits, as the table the generated code reads.
pub(super) fn byte_table(class: &ByteClass, negated: bool) -> ByteSet {
    std::array::from_fn(|byte| u8::from(class.contains(byte as u8) != negated))
}

/// The bytes `\b` and `\B` count as part of a word.
pub(super) fn word_table() -> ByteSet {
    std::array::from_fn(|byte| u8::from(is_word_byte(byte as u8)))
}

/// Raw slot entries a search keeps on the stack before it has to allocate.
///
/// Iteration runs one search per match, so an allocation here is an allocation
/// per match. Eight entries cover a pattern with three groups; past that the
/// buffer spills to the heap.
const INLINE_SLOTS: usize = 8;

/// Picks the stack buffer when the pattern fits it, and allocates otherwise.
fn slot_buffer<'a>(
    len: usize,
    inline: &'a mut [i64; INLINE_SLOTS],
    spilled: &'a mut Vec<i64>,
) -> &'a mut [i64] {
    match inline.get_mut(..len) {
        Some(slots) => slots,
        None => {
            *spilled = vec![-1; len];
            spilled
        }
    }
}

/// Copies the interpreter's answer into a raw slot buffer.
/// Returns whether there was a match to copy.
fn write_slots(slots: &mut [i64], caps: Option<&[Option<(usize, usize)>]>) -> bool {
    slots.fill(-1);
    let Some(caps) = caps else {
        return false;
    };
    for (pair, group) in slots.chunks_exact_mut(2).zip(caps) {
        if let (Some(&(start, end)), [first, second]) = (group.as_ref(), pair) {
            (*first, *second) = (start as i64, end as i64);
        }
    }
    true
}

/// A compiled backtracking regex.
pub struct BacktrackingJit {
    /// Executable code buffer (kept alive for the function pointer).
    #[allow(dead_code)]
    code: ExecutableBuffer,
    /// Entry point for matching.
    match_fn: MatchFn,
    /// The program the code was generated from.
    ///
    /// It answers a search that fills the generated code's fixed undo stack (see
    /// [`STACK_EXHAUSTED`]); the interpreter's stack grows with demand.
    vm: BacktrackingVm,
}

impl BacktrackingJit {
    /// Returns whether the pattern matches anywhere in the input.
    pub fn is_match(&self, input: &[u8]) -> bool {
        self.find(input).is_some()
    }

    /// Runs the generated code over `input` from `from`, leaving the raw slots in
    /// `slots`.
    ///
    /// `Ok(true)`/`Ok(false)` is a finished search; `Err(Retry)` means it ran out
    /// of undo stack and the caller must ask the interpreter, and `Err(Budget)`
    /// means the caller's own limit stopped it.
    fn run(
        &self,
        input: &[u8],
        from: usize,
        limit: u64,
        slots: &mut [i64],
    ) -> std::result::Result<bool, Halt> {
        assert!(from <= input.len() && slots.len() == self.slot_len());
        slots.fill(-1);
        if let Some(first) = slots.first_mut() {
            *first = from as i64;
        }
        // SAFETY: the code reads `input` only below its length, keeps the start
        // position at or below it, and addresses the slots of the program it was
        // generated from, which is how long `slots` was just checked to be.
        let result =
            unsafe { (self.match_fn)(input.as_ptr(), input.len(), slots.as_mut_ptr(), limit) };

        match result {
            STACK_EXHAUSTED => Err(Halt::Retry),
            BUDGET_EXHAUSTED => Err(Halt::Budget),
            result => Ok(result == MATCHED),
        }
    }

    /// Runs a search and leaves the raw slots in `slots`, which must hold
    /// [`Self::slot_len`] entries.
    ///
    /// This is the shared body of the capture and find entry points: `find` reads
    /// slot 0 straight out of the buffer instead of building a vector it would
    /// throw away, which matters because iteration calls it once per match.
    fn search(
        &self,
        input: &[u8],
        from: usize,
        limit: u64,
        slots: &mut [i64],
    ) -> std::result::Result<bool, BudgetExhausted> {
        match self.run(input, from, limit, slots) {
            Ok(found) => Ok(found),
            // A full stack is not an answer, so the search continues on the
            // interpreter, which grows its stack instead of capping it.
            Err(Halt::Retry) => {
                let caps = self.vm.try_captures_from(input, from, limit)?;
                Ok(write_slots(slots, caps.as_deref()))
            }
            Err(Halt::Budget) => Err(BudgetExhausted),
        }
    }

    /// Number of raw slots a search needs: the interpreter's, then its progress
    /// registers.
    fn slot_len(&self) -> usize {
        self.vm.slot_count() + self.vm.progress_regs
    }

    /// Finds the first match, returning (start, end).
    pub fn find(&self, input: &[u8]) -> Option<(usize, usize)> {
        self.captures(input).and_then(|caps| caps[0])
    }

    /// Returns capture groups for the first match.
    pub fn captures(&self, input: &[u8]) -> Option<Vec<Option<(usize, usize)>>> {
        self.try_captures_from(input, 0, DEFAULT_BACKTRACK_LIMIT)
            .unwrap_or(None)
    }

    /// [`Self::captures_from`] under an explicit step budget.
    ///
    /// The generated code spends one step per choice point and stops when the
    /// budget runs out. A search that instead fills its fixed choice-point stack
    /// is not out of budget, so it continues on the interpreter, which grows its
    /// stack rather than capping it, under what remains of the same budget.
    pub fn try_captures_from(
        &self,
        input: &[u8],
        from: usize,
        limit: u64,
    ) -> std::result::Result<Option<CaptureSlots>, BudgetExhausted> {
        if from > input.len() {
            return Ok(None);
        }
        let mut inline = [-1i64; INLINE_SLOTS];
        let mut spilled = Vec::new();
        let slots = slot_buffer(self.slot_len(), &mut inline, &mut spilled);
        if !self.search(input, from, limit, slots)? {
            return Ok(None);
        }
        Ok(Some(
            slots
                .chunks_exact(2)
                .take(self.vm.capture_count as usize + 1)
                .map(|pair| match (pair.first(), pair.get(1)) {
                    (Some(&start), Some(&end)) if start >= 0 && end >= 0 => {
                        Some((start as usize, end as usize))
                    }
                    _ => None,
                })
                .collect(),
        ))
    }

    /// Finds a match starting at or after the given position.
    pub fn find_at(&self, input: &[u8], start: usize) -> Option<(usize, usize)> {
        self.find_from(input, start)
    }

    /// Finds the leftmost match starting at or after `from`.
    ///
    /// The whole input stays visible, so anchors and `\b` see what precedes `from`.
    pub fn find_from(&self, input: &[u8], from: usize) -> Option<(usize, usize)> {
        if from > input.len() {
            return None;
        }
        let mut inline = [-1i64; INLINE_SLOTS];
        let mut spilled = Vec::new();
        let slots = slot_buffer(self.slot_len(), &mut inline, &mut spilled);
        if !self
            .search(input, from, DEFAULT_BACKTRACK_LIMIT, slots)
            .unwrap_or(false)
        {
            return None;
        }
        match (slots.first(), slots.get(1)) {
            (Some(&start), Some(&end)) if start >= 0 && end >= 0 => {
                Some((start as usize, end as usize))
            }
            _ => None,
        }
    }

    /// Returns capture groups for the leftmost match starting at or after `from`.
    pub fn captures_from(&self, input: &[u8], from: usize) -> Option<Vec<Option<(usize, usize)>>> {
        self.try_captures_from(input, from, DEFAULT_BACKTRACK_LIMIT)
            .unwrap_or(None)
    }

    /// Debug method to see raw results
    #[cfg(test)]
    pub fn debug_match(&self, input: &[u8]) -> (i64, Vec<i64>) {
        let mut captures = vec![-1; self.slot_len()];
        let result = match self.run(input, 0, DEFAULT_BACKTRACK_LIMIT, &mut captures) {
            Ok(true) => MATCHED,
            Ok(false) => NO_MATCH,
            Err(Halt::Retry) => STACK_EXHAUSTED,
            Err(Halt::Budget) => BUDGET_EXHAUSTED,
        };

        (result, captures)
    }
}

/// Compiles a HIR pattern to a backtracking JIT.
///
/// Returns an error for what the generated code cannot do, such as Unicode
/// codepoint classes; those patterns run on the interpreter.
pub fn compile_backtracking(hir: &Hir) -> Result<BacktrackingJit> {
    if hir.props.has_lookaround {
        return Err(Error::new(
            ErrorKind::Jit("Lookarounds not supported in backtracking JIT".to_string()),
            "",
        ));
    }
    let vm = BacktrackingVm::new(hir);
    let (code, match_fn) = BacktrackingCompiler::new(&vm)?.compile()?;
    Ok(BacktrackingJit { code, match_fn, vm })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::translate;
    use crate::parser::parse;

    fn compile_pattern(pattern: &str) -> Result<BacktrackingJit> {
        let ast = parse(pattern)?;
        let hir = translate(&ast)?;
        compile_backtracking(&hir)
    }

    #[test]
    fn test_literal_debug() {
        let jit = compile_pattern("hello").unwrap();
        let (result, caps) = jit.debug_match(b"hello");
        println!("result: {}, caps: {:?}", result, caps);
        assert!(result >= 0, "Expected match, got result={}", result);
    }

    #[test]
    fn test_literal() {
        let jit = compile_pattern("hello").unwrap();
        assert!(jit.is_match(b"hello"));
        assert!(jit.is_match(b"say hello world"));
        assert!(!jit.is_match(b"helo"));
    }

    #[test]
    fn test_simple_backref() {
        let jit = compile_pattern(r"(a)\1").unwrap();

        // Debug: check what we match
        let (result_aa, caps_aa) = jit.debug_match(b"aa");
        println!("(a)\\1 on 'aa': result={}, caps={:?}", result_aa, caps_aa);

        let (result_ab, caps_ab) = jit.debug_match(b"ab");
        println!("(a)\\1 on 'ab': result={}, caps={:?}", result_ab, caps_ab);

        let (result_a, caps_a) = jit.debug_match(b"a");
        println!("(a)\\1 on 'a': result={}, caps={:?}", result_a, caps_a);

        assert!(jit.is_match(b"aa"), "Should match 'aa'");
        assert!(!jit.is_match(b"ab"), "Should NOT match 'ab'");
        assert!(!jit.is_match(b"a"), "Should NOT match 'a'");
    }

    #[test]
    fn test_quoted_string() {
        let jit = compile_pattern(r#"(['"])[^'"]*\1"#).unwrap();

        let (r1, c1) = jit.debug_match(br#""hello""#);
        println!(r#"['"][^'"]*\1 on "hello": result={}, caps={:?}"#, r1, c1);

        let (r2, c2) = jit.debug_match(b"'world'");
        println!(r#"['"][^'"]*\1 on 'world': result={}, caps={:?}"#, r2, c2);

        let (r3, c3) = jit.debug_match(br#""mixed'"#);
        println!(r#"['"][^'"]*\1 on "mixed': result={}, caps={:?}"#, r3, c3);

        let (r4, c4) = jit.debug_match(b"'mixed\"");
        println!(r#"['"][^'"]*\1 on 'mixed": result={}, caps={:?}"#, r4, c4);

        assert!(jit.is_match(br#""hello""#), "Should match \"hello\"");
        assert!(jit.is_match(b"'world'"), "Should match 'world'");
        assert!(!jit.is_match(br#""mixed'"#), "Should NOT match \"mixed'");
        assert!(!jit.is_match(b"'mixed\""), "Should NOT match 'mixed\"");
    }

    #[test]
    fn test_alternation_backref() {
        let jit = compile_pattern(r"(a|b)\1").unwrap();

        let (result_aa, caps_aa) = jit.debug_match(b"aa");
        println!("(a|b)\\1 on 'aa': result={}, caps={:?}", result_aa, caps_aa);

        let (result_bb, caps_bb) = jit.debug_match(b"bb");
        println!("(a|b)\\1 on 'bb': result={}, caps={:?}", result_bb, caps_bb);

        let (result_ab, caps_ab) = jit.debug_match(b"ab");
        println!("(a|b)\\1 on 'ab': result={}, caps={:?}", result_ab, caps_ab);

        let (result_ba, caps_ba) = jit.debug_match(b"ba");
        println!("(a|b)\\1 on 'ba': result={}, caps={:?}", result_ba, caps_ba);

        assert!(jit.is_match(b"aa"), "Should match 'aa'");
        assert!(jit.is_match(b"bb"), "Should match 'bb'");
        assert!(!jit.is_match(b"ab"), "Should NOT match 'ab'");
        assert!(!jit.is_match(b"ba"), "Should NOT match 'ba'");
    }

    #[test]
    fn test_captures() {
        let jit = compile_pattern(r"(a)(b)\2\1").unwrap();
        let caps = jit.captures(b"abba").unwrap();
        assert_eq!(caps[0], Some((0, 4))); // Full match
        assert_eq!(caps[1], Some((0, 1))); // Group 1: "a"
        assert_eq!(caps[2], Some((1, 2))); // Group 2: "b"
    }
}
