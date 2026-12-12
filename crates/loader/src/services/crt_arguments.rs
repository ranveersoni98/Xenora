// SPDX-License-Identifier: GPL-3.0-or-later

//! The arguments and environment a hosted C program's startup code hands to
//! `main`.
//!
//! Documented: the global variables `__argc` (the argument count), `__argv` (a
//! pointer to the array of argument strings) and `_environ` (a pointer to the
//! array of environment strings), and ISO C's rule that a null pointer follows
//! the last argument.
//!
//! Inferred: that `__p___argc`, `__p___argv` and `__p__environ` return the
//! address of those variables, as the documented `__p__fmode` does for
//! `_fmode`. Microsoft lists all five functions here only by name.
//!
//! Xenora's choice, because nothing public describes it: what
//! `_configure_narrow_argv` and `_initialize_narrow_environment` do. The
//! arguments come from the host, as bytes with no code page; wildcards are not
//! expanded; and the environment initialization snapshots the process
//! environment block into the CRT's own copy, as the CRT does at startup.

use super::startup_info::command_line_fits;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::fmt;

const EINVAL: i32 = 22;
/// `_crt_argv_no_arguments`, `_crt_argv_unexpanded_arguments` and
/// `_crt_argv_expanded_arguments` (corecrt_startup.h).
const NO_ARGUMENTS: i32 = 0;
const UNEXPANDED_ARGUMENTS: i32 = 1;
const EXPANDED_ARGUMENTS: i32 = 2;
/// Xenora's separate byte budget for raw UTF-8 arguments, including their
/// terminators. The quoted command line has a UTF-16 limit of its own.
pub const MAX_PROGRAM_ARGUMENT_BYTES: usize = 32_767;

/// Why [`super::ServicesState::set_program_arguments`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramArgumentsError {
    /// An argument holds a NUL byte, which would end it early in the guest.
    ContainsNul,
    /// The raw arguments and their terminators exceed
    /// [`MAX_PROGRAM_ARGUMENT_BYTES`], or the quoted command line exceeds
    /// 32,767 UTF-16 units including the terminator.
    TooLong,
    /// The guest has already built `__argv` or read its command line; it would
    /// not see a change.
    AlreadyConfigured,
}

impl fmt::Display for ProgramArgumentsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ContainsNul => "a program argument contains a NUL byte",
            Self::TooLong => {
                "program arguments exceed 32,767 UTF-8 bytes or the quoted command line exceeds 32,767 UTF-16 units (including terminators)"
            }
            Self::AlreadyConfigured => "the guest has already configured its arguments",
        })
    }
}

impl std::error::Error for ProgramArgumentsError {}

/// Which of the three guest variables a `__p_` function points at. The value
/// is the variable's offset in their shared block.
#[derive(Clone, Copy)]
pub(super) enum Variable {
    Argc = 0,
    Argv = 8,
    Environ = 16,
}

#[derive(Default)]
pub(super) struct CrtArguments {
    /// What the host supplied, program name first.
    supplied: Option<Vec<Vec<u8>>>,
    /// Guest address of the block holding `__argc`, `__argv` and `_environ`.
    variables: Option<u64>,
    configured: bool,
    command_line_read: bool,
    environment_initialized: bool,
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

impl CrtArguments {
    pub(super) fn supply(&mut self, arguments: &[&str]) -> Result<(), ProgramArgumentsError> {
        if self.configured || self.command_line_read {
            return Err(ProgramArgumentsError::AlreadyConfigured);
        }
        if arguments.iter().any(|argument| argument.contains('\0')) {
            return Err(ProgramArgumentsError::ContainsNul);
        }
        let bytes = arguments
            .iter()
            .map(|argument| argument.len() + 1)
            .fold(0, usize::saturating_add);
        if bytes > MAX_PROGRAM_ARGUMENT_BYTES || !command_line_fits(arguments) {
            return Err(ProgramArgumentsError::TooLong);
        }
        self.supplied = Some(
            arguments
                .iter()
                .map(|argument| argument.as_bytes().to_vec())
                .collect(),
        );
        Ok(())
    }

    /// The arguments as text, for the command line. They cannot change after
    /// that. With no host input there is one, the empty program name.
    pub(super) fn for_command_line(&mut self) -> Vec<String> {
        self.command_line_read = true;
        let default = [Vec::new()];
        let arguments = self.supplied.as_deref().unwrap_or(&default);
        arguments
            .iter()
            .map(|argument| String::from_utf8_lossy(argument).into_owned())
            .collect()
    }

    /// Guest address of one of the three variables. They are allocated
    /// together from the process heap on first use. When host arguments were
    /// supplied, the block is pre-filled with them at allocation time (as
    /// larpcity pre-fills its cells before the title runs): a guest that
    /// reads `__p___argc`/`__p___argv` before ever calling
    /// `_configure_narrow_argv` must still see the real invocation, not
    /// zeros. A later `configure` call then changes nothing.
    pub(super) fn address(
        &mut self,
        memory: &mut GuestMemory,
        variable: Variable,
    ) -> Result<u64, ExitReason> {
        let base = match self.variables {
            Some(base) => base,
            None => {
                let base = memory
                    .map_heap_allocation(PROCESS_HEAP, 24)
                    .map_err(fault)?;
                self.variables = Some(base);
                if self.supplied.is_some() && !self.configured {
                    self.configure(memory, UNEXPANDED_ARGUMENTS)?;
                }
                base
            }
        };
        Ok(base + variable as u64)
    }

    /// `_configure_narrow_argv`. Modes 1 and 2 build `__argc` and `__argv`
    /// once; a later call changes nothing. Mode 0 builds nothing. Any other
    /// mode is refused with `EINVAL`.
    pub(super) fn configure(
        &mut self,
        memory: &mut GuestMemory,
        mode: i32,
    ) -> Result<i32, ExitReason> {
        match mode {
            NO_ARGUMENTS => return Ok(0),
            UNEXPANDED_ARGUMENTS | EXPANDED_ARGUMENTS => {}
            _ => return Ok(EINVAL),
        }
        if self.configured {
            return Ok(0);
        }
        // With no host input the program name is not available, and ISO C
        // then makes argv[0] the empty string.
        let default = [Vec::new()];
        let arguments = self.supplied.as_deref().unwrap_or(&default);
        let table_bytes = 8 * (arguments.len() + 1);
        let string_bytes: usize = arguments.iter().map(|argument| argument.len() + 1).sum();
        let table = memory
            .map_heap_allocation(PROCESS_HEAP, table_bytes + string_bytes)
            .map_err(fault)?;
        // The pointers first, then the strings. The block starts as zeros, so
        // the pointer after the last argument and every terminator are in place.
        let mut string = table + table_bytes as u64;
        for (index, argument) in arguments.iter().enumerate() {
            memory
                .write_u64(table + 8 * index as u64, string)
                .map_err(fault)?;
            memory.write_bytes(string, argument).map_err(fault)?;
            string += argument.len() as u64 + 1;
        }
        let count = arguments.len() as u32;
        // Mark configured before the cell lookups below: `address` would
        // otherwise pre-fill (building a second table) on this first use.
        self.configured = true;
        let argc = self.address(memory, Variable::Argc)?;
        let argv = self.address(memory, Variable::Argv)?;
        memory.write_u32(argc, count).map_err(fault)?;
        memory.write_u64(argv, table).map_err(fault)?;
        self.configured = true;
        Ok(0)
    }

    /// `_initialize_narrow_environment`. Seeds the CRT's own environment
    /// from the process environment block once, as the CRT snapshots it at
    /// startup, then points `_environ` at the table over the CRT-owned
    /// strings.
    pub(super) fn initialize_environment(
        &mut self,
        memory: &mut GuestMemory,
        entries: &[(String, String)],
        crt_environment: &mut Vec<(String, u64)>,
    ) -> Result<i32, ExitReason> {
        if !self.environment_initialized {
            // The CRT copies the process block into its own environment at
            // startup: every variable becomes a CRT-owned `NAME=value`
            // string the logical copy carries. A variable the program
            // already inserted through `_putenv` keeps its CRT-owned form,
            // as the CRT's own copy wins over the block it started from.
            for (name, value) in entries {
                if crt_environment
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case(name))
                {
                    continue;
                }
                let bytes = format!("{name}={value}").into_bytes();
                let allocation = memory
                    .map_heap_allocation(PROCESS_HEAP, bytes.len() + 1)
                    .map_err(fault)?;
                memory.write_bytes(allocation, &bytes).map_err(fault)?;
                memory
                    .write_u8(allocation + bytes.len() as u64, 0)
                    .map_err(fault)?;
                crt_environment.push((name.clone(), allocation));
            }
            self.rebuild_environment_table(memory, crt_environment)?;
            self.environment_initialized = true;
        }
        Ok(0)
    }

    /// The `_environ` table over the CRT environment's strings, rebuilt as
    /// the CRT rebuilds it when the environment changes: one pointer per
    /// CRT-owned `NAME=value` string, in the copy's order, then the null
    /// terminator. Only the table is new; the strings are the CRT-owned
    /// allocations the copy already names, and the retired tables leak the
    /// way the CRT's own reallocation leaves the old ones unreachable.
    pub(super) fn rebuild_environment_table(
        &mut self,
        memory: &mut GuestMemory,
        crt_environment: &[(String, u64)],
    ) -> Result<(), ExitReason> {
        let table = memory
            .map_heap_allocation(PROCESS_HEAP, 8 * (crt_environment.len() + 1))
            .map_err(fault)?;
        for (index, (_, pointer)) in crt_environment.iter().enumerate() {
            memory
                .write_u64(table + 8 * index as u64, *pointer)
                .map_err(fault)?;
        }
        let environ = self.address(memory, Variable::Environ)?;
        memory.write_u64(environ, table).map_err(fault)?;
        Ok(())
    }
}

pub(super) fn register_phoenix_private_startup(
    registry: &mut crate::imports::ImportRegistry,
    state: &std::sync::Arc<super::ServicesState>,
) {
    use crate::imports::ServiceStatus;
    use std::sync::Arc;
    const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
    // The private spellings operate on the SAME state instance as the
    // ucrtbase/api-ms-runtime spellings, so __argc/__argv cells written
    // here are the ones __p___argc/__p___argv hand out (a guest comparing
    // argv[1] early in main must see the supplied arguments either way).
    let st = Arc::clone(state);
    registry.register_with_status(
        P,
        "_o__configure_narrow_argv",
        ServiceStatus::Partial,
        move |a, _, m| {
            // Wildcard expansion is not available in this runtime; preserve the
            // existing argument model's explicit bounded behavior.
            st.crt_arguments()
                .configure(m, a.rcx as i32)
                .map(|v| u64::from(v as u32))
        },
    );
    let st = Arc::clone(state);
    registry.register_with_status(
        P,
        "_o__initialize_narrow_environment",
        ServiceStatus::Partial,
        move |_, _, m| {
            let entries = st.environment_block_entries();
            let mut arguments = st.crt_arguments();
            let mut crt_environment = st.crt_environment.lock().expect("crt environment");
            arguments
                .initialize_environment(m, &entries, &mut crt_environment)
                .map(|v| u64::from(v as u32))
        },
    );
}
