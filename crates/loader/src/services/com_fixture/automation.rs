// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, opt-in Automation ABI for synthetic guest fixtures.
//!
//! Public ABI references:
//! - https://learn.microsoft.com/en-us/previous-versions/windows/desktop/automat/bstr
//! - https://learn.microsoft.com/en-us/windows/win32/api/oaidl/ns-oaidl-variant
//! - https://learn.microsoft.com/en-us/windows/win32/api/oaidl/ns-oaidl-safearray
//! - https://learn.microsoft.com/en-us/windows/win32/api/oleauto/
//! - https://learn.microsoft.com/en-us/previous-versions/windows/desktop/automat/data-type-conversion-functions
//! - https://learn.microsoft.com/en-us/windows/win32/api/oleauto/nf-oleauto-vari4fromr8
//! - https://learn.microsoft.com/en-us/windows/win32/api/oleauto/nf-oleauto-varui8fromr8
//!
//! The bounded float-to-integer ties-to-even policy is informed by the public
//! VBA coercion specification, without an observed Windows OLE edge-case oracle:
//! https://learn.microsoft.com/en-us/openspecs/microsoft_general_purpose_programming_languages/ms-vbal/56fb78c3-a0ea-4bf0-8ee4-eb5f89bda4f7

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const UNEXPECTED: u64 = 0x8000_ffff;
const INVALID: u64 = 0x8007_0057;
const NOMEM: u64 = 0x8007_000e;
const BADTYPE: u64 = 0x8002_0008;
const MISMATCH: u64 = 0x8002_0005;
const OVERFLOW: u64 = 0x8002_000a;
const BADINDEX: u64 = 0x8002_000b;
const LOCKED: u64 = 0x8002_000d;
const LIMIT: usize = 4096;
const OBJECT_LIMIT: usize = 256;
const BSTR: u16 = 8;
const ARRAY: u16 = 0x2000;
const BOOL: u16 = 11;
const R4: u16 = 4;
const R8: u16 = 5;
const VARIANT_SIZE: usize = 24;
const FADF_FIXEDSIZE: u16 = 0x0010;

type Hr<T> = Result<T, u64>;

fn width(vt: u16) -> Option<usize> {
    match vt {
        16 | 17 => Some(1),
        2 | 18 | BOOL => Some(2),
        3 | 4 | 19 | 22 | 23 => Some(4),
        5 | 20 | 21 => Some(8),
        _ => None,
    }
}

fn read(memory: &GuestMemory, address: u64, data: &mut [u8]) -> Hr<()> {
    memory.read_bytes(address, data).map_err(|_| INVALID)
}
fn write(memory: &mut GuestMemory, address: u64, data: &[u8]) -> Hr<()> {
    memory.write_bytes(address, data).map_err(|_| INVALID)
}
fn overlaps(address: u64, len: usize, other: u64, other_len: usize) -> Hr<bool> {
    let end = address.checked_add(len as u64).ok_or(INVALID)?;
    let other_end = other.checked_add(other_len as u64).ok_or(INVALID)?;
    Ok(address < other_end && other < end)
}

fn writable(memory: &GuestMemory, address: u64, size: usize) -> Hr<()> {
    memory.check_write(address, size).map_err(|_| INVALID)
}

#[derive(Clone, Copy)]
struct Array {
    vt: u16,
    lower: i32,
    count: u32,
    locks: u32,
    features: u16,
}

impl Array {
    fn size(self) -> usize {
        width(self.vt).expect("validated array type")
    }
    fn bytes(self) -> usize {
        self.count as usize * self.size()
    }
    fn upper(self) -> i32 {
        // Validated on creation, including the empty-array case.
        (i64::from(self.lower) + i64::from(self.count) - 1) as i32
    }
    fn element(self, base: u64, index: i32) -> Hr<u64> {
        if index < self.lower || index > self.upper() {
            return Err(BADINDEX);
        }
        Ok(base + 32 + (i64::from(index) - i64::from(self.lower)) as u64 * self.size() as u64)
    }
    fn descriptor(self, base: u64) -> [u8; 32] {
        let mut data = [0; 32];
        data[..2].copy_from_slice(&1u16.to_le_bytes());
        data[2..4].copy_from_slice(&self.features.to_le_bytes());
        data[4..8].copy_from_slice(&(self.size() as u32).to_le_bytes());
        data[8..12].copy_from_slice(&self.locks.to_le_bytes());
        data[16..24].copy_from_slice(&(base + 32).to_le_bytes());
        data[24..28].copy_from_slice(&self.count.to_le_bytes());
        data[28..32].copy_from_slice(&self.lower.to_le_bytes());
        data
    }
}

#[derive(Default)]
struct Automation {
    heap: Option<u64>,
    strings: BTreeMap<u64, usize>,
    arrays: BTreeMap<u64, Array>,
}

impl Automation {
    fn allocate(&mut self, memory: &mut GuestMemory, size: usize) -> Hr<u64> {
        if self.strings.len() + self.arrays.len() >= OBJECT_LIMIT {
            return Err(NOMEM);
        }
        let heap = match self.heap {
            Some(heap) if memory.has_heap(heap) => heap,
            _ => {
                let heap = memory.create_private_heap(0).ok_or(NOMEM)?;
                self.heap = Some(heap);
                heap
            }
        };
        memory.map_heap_allocation(heap, size).map_err(|_| NOMEM)
    }

    fn release(&self, memory: &mut GuestMemory, base: u64) -> Hr<()> {
        if self
            .heap
            .is_some_and(|heap| memory.release_heap_allocation(heap, base))
        {
            Ok(())
        } else {
            Err(INVALID)
        }
    }

    fn alloc_string(&mut self, memory: &mut GuestMemory, bytes: &[u8]) -> Hr<u64> {
        let mut data = Vec::with_capacity(bytes.len() + 6);
        data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        data.extend_from_slice(bytes);
        data.extend_from_slice(&[0, 0]);
        let base = self.allocate(memory, data.len())?;
        if let Err(error) = write(memory, base, &data) {
            self.release(memory, base)?;
            return Err(error);
        }
        self.strings.insert(base + 4, bytes.len());
        Ok(base + 4)
    }

    fn string_bytes(&self, memory: &GuestMemory, pointer: u64) -> Hr<Vec<u8>> {
        if pointer == 0 {
            return Ok(Vec::new());
        }
        let len = *self.strings.get(&pointer).ok_or(INVALID)?;
        let mut bytes = vec![0; len];
        read(memory, pointer, &mut bytes)?;
        Ok(bytes)
    }

    fn free_string(&mut self, memory: &mut GuestMemory, pointer: u64) -> Hr<()> {
        if pointer == 0 {
            return Ok(());
        }
        if !self.strings.contains_key(&pointer) {
            return Err(INVALID);
        }
        self.release(memory, pointer - 4)?;
        self.strings.remove(&pointer);
        Ok(())
    }

    fn create_array(&mut self, memory: &mut GuestMemory, array: Array) -> Hr<u64> {
        if width(array.vt).is_none() {
            return Err(BADTYPE);
        }
        if array.count as usize > LIMIT
            || i32::try_from(i64::from(array.lower) + i64::from(array.count) - 1).is_err()
        {
            return Err(INVALID);
        }
        let base = self.allocate(memory, 32 + array.bytes())?;
        if let Err(error) = write(memory, base, &array.descriptor(base)) {
            self.release(memory, base)?;
            return Err(error);
        }
        self.arrays.insert(base, array);
        Ok(base)
    }

    fn array(&self, pointer: u64) -> Hr<Array> {
        self.arrays.get(&pointer).copied().ok_or(INVALID)
    }

    fn destroy(&mut self, memory: &mut GuestMemory, pointer: u64) -> Hr<()> {
        if pointer == 0 {
            return Ok(());
        }
        if self.array(pointer)?.locks != 0 {
            return Err(LOCKED);
        }
        self.release(memory, pointer)?;
        self.arrays.remove(&pointer);
        Ok(())
    }

    fn validate_variant(&self, variant: Variant, clearing: bool) -> Hr<()> {
        let pointer = variant.value();
        match variant.vt() {
            0 | 1 => Ok(()),
            BSTR if pointer == 0 || self.strings.contains_key(&pointer) => Ok(()),
            vt if vt & ARRAY != 0 && width(vt ^ ARRAY).is_some() => {
                if pointer == 0 {
                    return Ok(());
                }
                let array = self.array(pointer)?;
                if array.vt != vt ^ ARRAY {
                    return Err(BADTYPE);
                }
                if clearing && array.locks != 0 {
                    return Err(LOCKED);
                }
                Ok(())
            }
            BOOL if !matches!(pointer as u16, 0 | 0xffff) => Err(MISMATCH),
            vt if width(vt).is_some() => Ok(()),
            BSTR => Err(INVALID),
            _ => Err(BADTYPE),
        }
    }

    fn validate_destination(&self, memory: &GuestMemory, address: u64, variant: Variant) -> Hr<()> {
        self.validate_variant(variant, true)?;
        writable(memory, address, VARIANT_SIZE)?;
        self.validate_release_overlap(memory, address, variant)
    }

    fn validate_release_overlap(
        &self,
        memory: &GuestMemory,
        address: u64,
        variant: Variant,
    ) -> Hr<()> {
        let base = match variant.vt() {
            BSTR if variant.value() != 0 => variant.value() - 4,
            vt if vt & ARRAY != 0 && variant.value() != 0 => variant.value(),
            _ => return Ok(()),
        };
        // The output may not be inside the allocation it is about to release,
        // including any page-rounded portion beyond the logical payload.
        for at in [
            address,
            address
                .checked_add(VARIANT_SIZE as u64 - 1)
                .ok_or(INVALID)?,
        ] {
            if memory
                .committed_region_info(at)
                .is_some_and(|region| region.allocation_base == base)
            {
                return Err(INVALID);
            }
        }
        Ok(())
    }

    fn clear(&mut self, memory: &mut GuestMemory, variant: Variant) -> Hr<()> {
        self.validate_variant(variant, true)?;
        match variant.vt() {
            BSTR => self.free_string(memory, variant.value()),
            vt if vt & ARRAY != 0 => self.destroy(memory, variant.value()),
            _ => Ok(()),
        }
    }

    fn clone_variant(&mut self, memory: &mut GuestMemory, variant: Variant) -> Hr<Variant> {
        self.validate_variant(variant, false)?;
        let pointer = variant.value();
        let vt = variant.vt();
        if pointer == 0 {
            return Ok(variant);
        }
        if vt == BSTR {
            let bytes = self.string_bytes(memory, pointer)?;
            return Ok(Variant::new(vt, self.alloc_string(memory, &bytes)?));
        }
        if vt & ARRAY != 0 {
            let mut array = self.array(pointer)?;
            let mut bytes = vec![0; array.bytes()];
            if !bytes.is_empty() {
                read(memory, pointer + 32, &mut bytes)?;
            }
            array.locks = 0;
            let new = self.create_array(memory, array)?;
            if !bytes.is_empty()
                && let Err(error) = write(memory, new + 32, &bytes)
            {
                self.destroy(memory, new)?;
                return Err(error);
            }
            return Ok(Variant::new(vt, new));
        }
        Ok(variant)
    }

    fn convert(&mut self, memory: &mut GuestMemory, source: Variant, vt: u16) -> Hr<Variant> {
        self.validate_variant(source, false)?;
        if source.vt() == vt {
            return self.clone_variant(memory, source);
        }
        // The unsigned representation of Automation TRUE requires separate
        // coercion semantics; this fixture accepts only signed BOOL conversions.
        if source.vt() == BOOL && matches!(vt, 17 | 18 | 19 | 21 | 23) {
            return Err(MISMATCH);
        }
        if matches!(source.vt(), R4 | R8) {
            if vt == BSTR {
                return Err(MISMATCH);
            }
            return Variant::from_float(vt, source.float()?);
        }
        let number = if source.vt() == BSTR {
            // Decimal and locale-aware floating-point string coercions are
            // outside the fixture ABI.
            if matches!(vt, R4 | R8) {
                return Err(MISMATCH);
            }
            let bytes = self.string_bytes(memory, source.value())?;
            let words: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16(&words)
                .map_err(|_| MISMATCH)?
                .trim()
                .parse::<i128>()
                .map_err(|_| MISMATCH)?
        } else {
            source.integer()?
        };
        if vt == BSTR {
            let bytes: Vec<u8> = number
                .to_string()
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            Ok(Variant::new(BSTR, self.alloc_string(memory, &bytes)?))
        } else {
            Variant::from_integer(vt, number)
        }
    }

    fn replace(&mut self, memory: &mut GuestMemory, args: &Win64Args, convert: bool) -> Hr<()> {
        let destination = Variant::read(memory, args.rcx)?;
        self.validate_destination(memory, args.rcx, destination)?;
        let source = Variant::read(memory, args.rdx)?;
        self.validate_release_overlap(memory, args.rdx, destination)?;
        self.validate_variant(source, false)?;
        if !convert && args.rcx == args.rdx {
            return Ok(());
        }
        if args.rcx != args.rdx && args.rcx.abs_diff(args.rdx) < VARIANT_SIZE as u64 {
            return Err(INVALID);
        }
        // Reject two distinct VARIANT records claiming ownership of the same allocation.
        if args.rcx != args.rdx
            && destination.value() != 0
            && destination.value() == source.value()
            && (destination.vt() == BSTR || destination.vt() & ARRAY != 0)
            && (source.vt() == BSTR || source.vt() & ARRAY != 0)
        {
            return Err(INVALID);
        }
        // This bounded fixture allocates the replacement before clearing the
        // destination. Whereas Windows VariantCopy clears the destination
        // first, a failed copy/coercion here preserves the original value.
        let replacement = if convert {
            if args.r8 as u16 != 0 {
                return Err(INVALID);
            }
            self.convert(memory, source, args.r9 as u16)?
        } else {
            self.clone_variant(memory, source)?
        };
        if let Err(error) = self.clear(memory, destination) {
            self.clear(memory, replacement)?;
            return Err(error);
        }
        write(memory, args.rcx, &replacement.0)
    }
}

#[derive(Clone, Copy)]
struct Variant([u8; VARIANT_SIZE]);

impl Variant {
    fn new(vt: u16, value: u64) -> Self {
        let mut data = [0; VARIANT_SIZE];
        data[..2].copy_from_slice(&vt.to_le_bytes());
        data[8..16].copy_from_slice(&value.to_le_bytes());
        Self(data)
    }
    fn read(memory: &GuestMemory, address: u64) -> Hr<Self> {
        let mut data = [0; VARIANT_SIZE];
        read(memory, address, &mut data)?;
        Ok(Self(data))
    }
    fn vt(self) -> u16 {
        u16::from_le_bytes(self.0[..2].try_into().expect("variant type"))
    }
    fn value(self) -> u64 {
        u64::from_le_bytes(self.0[8..16].try_into().expect("variant value"))
    }
    fn integer(self) -> Hr<i128> {
        let value = self.value();
        Ok(match self.vt() {
            0 => 0,
            16 => i128::from(value as i8),
            17 => i128::from(value as u8),
            2 | BOOL => i128::from(value as i16),
            18 => i128::from(value as u16),
            3 | 22 => i128::from(value as i32),
            19 | 23 => i128::from(value as u32),
            20 => i128::from(value as i64),
            21 => i128::from(value),
            _ => return Err(MISMATCH),
        })
    }
    fn float(self) -> Hr<f64> {
        match self.vt() {
            R4 => Ok(f64::from(f32::from_bits(self.value() as u32))),
            R8 => Ok(f64::from_bits(self.value())),
            _ => Err(MISMATCH),
        }
    }
    fn from_float(vt: u16, number: f64) -> Hr<Self> {
        // Type changes require a finite operand. Same-type copies preserve
        // the original representation before reaching this conversion.
        if !number.is_finite() {
            return Err(OVERFLOW);
        }
        match vt {
            R4 => {
                if number.abs() > f64::from(f32::MAX) {
                    return Err(OVERFLOW);
                }
                Ok(Self::new(R4, u64::from((number as f32).to_bits())))
            }
            R8 => Ok(Self::new(R8, number.to_bits())),
            BOOL => Self::from_integer(BOOL, i128::from(number != 0.0)),
            2 | 3 | 16..=23 => {
                let rounded = number.round_ties_even();
                // The global supported integer interval is [-2^63, 2^64).
                // Test exact power-of-two boundaries before casting; casting
                // would otherwise saturate, and u64::MAX as f64 equals 2^64.
                const MIN: f64 = -9_223_372_036_854_775_808.0;
                const END: f64 = 18_446_744_073_709_551_616.0;
                if !(MIN..END).contains(&rounded) {
                    return Err(OVERFLOW);
                }
                // Narrower signed/unsigned ranges are checked by from_integer.
                Self::from_integer(vt, rounded as i128)
            }
            _ => Err(BADTYPE),
        }
    }
    fn from_integer(vt: u16, number: i128) -> Hr<Self> {
        let value = match vt {
            R4 => {
                // Direct rounding to f32 avoids intermediate f64 double rounding.
                u64::from((number as f32).to_bits())
            }
            R8 => (number as f64).to_bits(),
            16 => i8::try_from(number).map_err(|_| OVERFLOW)? as u8 as u64,
            17 => u8::try_from(number).map_err(|_| OVERFLOW)? as u64,
            2 => i16::try_from(number).map_err(|_| OVERFLOW)? as u16 as u64,
            18 => u16::try_from(number).map_err(|_| OVERFLOW)? as u64,
            3 | 22 => i32::try_from(number).map_err(|_| OVERFLOW)? as u32 as u64,
            19 | 23 => u32::try_from(number).map_err(|_| OVERFLOW)? as u64,
            20 => i64::try_from(number).map_err(|_| OVERFLOW)? as u64,
            21 => u64::try_from(number).map_err(|_| OVERFLOW)?,
            BOOL => {
                if number == 0 {
                    0
                } else {
                    0xffff
                }
            }
            _ => return Err(BADTYPE),
        };
        Ok(Self::new(vt, value))
    }
}

fn input_string(memory: &GuestMemory, pointer: u64, length: Option<usize>) -> Hr<Vec<u8>> {
    if let Some(length) = length {
        if length > LIMIT {
            return Err(NOMEM);
        }
        let mut bytes = vec![0; length * 2];
        if pointer != 0 && length != 0 {
            read(memory, pointer, &mut bytes)?;
        }
        return Ok(bytes);
    }
    let mut bytes = Vec::new();
    for offset in 0..=LIMIT {
        let address = pointer.checked_add((offset * 2) as u64).ok_or(INVALID)?;
        let word = memory.read_u16(address).map_err(|_| INVALID)?;
        if word == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    Err(NOMEM)
}

type Handler = fn(&mut Automation, &Win64Args, &mut GuestMemory) -> Hr<u64>;

fn register_handler(
    registry: &mut ImportRegistry,
    module: &'static str,
    state: &Arc<Mutex<Automation>>,
    name: &'static str,
    handler: Handler,
    pointer_result: bool,
) {
    let state = Arc::clone(state);
    registry.register_with_status(
        module,
        name,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let mut state = state.lock().expect("Automation state");
            match handler(&mut state, args, memory) {
                Ok(value) => Ok(value),
                Err(_)
                    if matches!(
                        name,
                        "SysFreeString" | "SysStringLen" | "SysStringByteLen" | "VariantInit"
                    ) =>
                {
                    Err(ExitReason::IllegalInstruction(0xfe))
                }
                Err(_) if pointer_result => Ok(0),
                Err(hr) => Ok(hr),
            }
        },
    );
}

pub(super) fn register(registry: &mut ImportRegistry) {
    register_subset(registry, "xenora_automation_fixture.dll", false);
}

pub(super) fn register_arrays(registry: &mut ImportRegistry) {
    register_subset(registry, "oleaut32.dll", true);
}

fn register_subset(
    registry: &mut ImportRegistry,
    module: &'static str,
    arrays_only: bool,
) {
    let state = Arc::new(Mutex::new(Automation::default()));
    let handlers: &[(&str, Handler, bool)] = &[
        (
            "SysAllocString",
            |state, args, memory| {
                if args.rcx == 0 {
                    return Ok(0);
                }
                let bytes = input_string(memory, args.rcx, None)?;
                state.alloc_string(memory, &bytes)
            },
            true,
        ),
        (
            "SysAllocStringLen",
            |state, args, memory| {
                let bytes = input_string(memory, args.rcx, Some(args.rdx as u32 as usize))?;
                state.alloc_string(memory, &bytes)
            },
            true,
        ),
        (
            "SysFreeString",
            |state, args, memory| {
                state.free_string(memory, args.rcx)?;
                Ok(0)
            },
            false,
        ),
        (
            "SysStringLen",
            |state, args, _| {
                if args.rcx == 0 {
                    return Ok(0);
                }
                Ok((*state.strings.get(&args.rcx).ok_or(INVALID)? / 2) as u64)
            },
            true,
        ),
        (
            "SysStringByteLen",
            |state, args, _| {
                if args.rcx == 0 {
                    return Ok(0);
                }
                Ok(*state.strings.get(&args.rcx).ok_or(INVALID)? as u64)
            },
            true,
        ),
        (
            "VariantInit",
            |_, args, memory| {
                write(memory, args.rcx, &[0; VARIANT_SIZE])?;
                Ok(0)
            },
            false,
        ),
        (
            "VariantClear",
            |state, args, memory| {
                let variant = Variant::read(memory, args.rcx)?;
                state.validate_destination(memory, args.rcx, variant)?;
                state.clear(memory, variant)?;
                write(memory, args.rcx, &[0; VARIANT_SIZE])?;
                Ok(0)
            },
            false,
        ),
        (
            "VariantCopy",
            |state, args, memory| {
                state.replace(memory, args, false)?;
                Ok(0)
            },
            false,
        ),
        (
            "VariantChangeType",
            |state, args, memory| {
                state.replace(memory, args, true)?;
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayCreateVector",
            |state, args, memory| {
                state.create_array(
                    memory,
                    Array {
                        vt: args.rcx as u16,
                        lower: args.rdx as i32,
                        count: args.r8 as u32,
                        locks: 0,
                        features: FADF_FIXEDSIZE,
                    },
                )
            },
            true,
        ),
        (
            "SafeArrayCreate",
            |state, args, memory| {
                if args.rdx as u32 != 1 {
                    return Err(INVALID);
                }
                let mut bound = [0; 8];
                read(memory, args.r8, &mut bound)?;
                state.create_array(
                    memory,
                    Array {
                        vt: args.rcx as u16,
                        count: u32::from_le_bytes(bound[..4].try_into().expect("count")),
                        lower: i32::from_le_bytes(bound[4..].try_into().expect("lower")),
                        locks: 0,
                        features: 0,
                    },
                )
            },
            true,
        ),
        (
            "SafeArrayDestroy",
            |state, args, memory| {
                state.destroy(memory, args.rcx)?;
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayAccessData",
            |state, args, memory| {
                let mut array = state.array(args.rcx)?;
                writable(memory, args.rdx, 8)?;
                writable(memory, args.rcx, 32)?;
                // Output may not alias the descriptor.
                if overlaps(args.rdx, 8, args.rcx, 32)? {
                    return Err(INVALID);
                }
                array.locks = array.locks.checked_add(1).ok_or(UNEXPECTED)?;
                write(memory, args.rdx, &(args.rcx + 32).to_le_bytes())?;
                write(memory, args.rcx, &array.descriptor(args.rcx))?;
                state.arrays.insert(args.rcx, array);
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayUnaccessData",
            |state, args, memory| {
                let mut array = state.array(args.rcx)?;
                array.locks = array.locks.checked_sub(1).ok_or(UNEXPECTED)?;
                write(memory, args.rcx, &array.descriptor(args.rcx))?;
                state.arrays.insert(args.rcx, array);
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayGetDim",
            |state, args, _| Ok(u64::from(state.arrays.contains_key(&args.rcx))),
            true,
        ),
        (
            "SafeArrayGetLBound",
            |state, args, memory| {
                let array = state.array(args.rcx)?;
                if args.rdx as u32 != 1 {
                    return Err(BADINDEX);
                }
                if overlaps(args.r8, 4, args.rcx, 32)? {
                    return Err(INVALID);
                }
                write(memory, args.r8, &array.lower.to_le_bytes())?;
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayGetUBound",
            |state, args, memory| {
                let array = state.array(args.rcx)?;
                if args.rdx as u32 != 1 {
                    return Err(BADINDEX);
                }
                if overlaps(args.r8, 4, args.rcx, 32)? {
                    return Err(INVALID);
                }
                write(memory, args.r8, &array.upper().to_le_bytes())?;
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayGetElement",
            |state, args, memory| {
                let array = state.array(args.rcx)?;
                let index = memory.read_u32(args.rdx).map_err(|_| INVALID)? as i32;
                let address = array.element(args.rcx, index)?;
                let mut bytes = [0; 8];
                read(memory, address, &mut bytes[..array.size()])?;
                if overlaps(args.r8, array.size(), args.rcx, 32)? {
                    return Err(INVALID);
                }
                write(memory, args.r8, &bytes[..array.size()])?;
                Ok(0)
            },
            false,
        ),
        (
            "SafeArrayPutElement",
            |state, args, memory| {
                let array = state.array(args.rcx)?;
                let index = memory.read_u32(args.rdx).map_err(|_| INVALID)? as i32;
                let address = array.element(args.rcx, index)?;
                let mut bytes = [0; 8];
                read(memory, args.r8, &mut bytes[..array.size()])?;
                write(memory, address, &bytes[..array.size()])?;
                Ok(0)
            },
            false,
        ),
    ];
    for &(name, handler, pointer_result) in handlers {
        if !arrays_only || name.starts_with("SafeArray") {
            register_handler(
                registry, module, &state, name, handler, pointer_result
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_bool_requires_automation_representation() {
        let state = Automation::default();
        assert!(state.validate_variant(Variant::new(BOOL, 0), false).is_ok());
        assert!(
            state
                .validate_variant(Variant::new(BOOL, 0xffff), false)
                .is_ok()
        );
        assert_eq!(
            state.validate_variant(Variant::new(BOOL, 1), false),
            Err(MISMATCH)
        );
    }

    #[test]
    fn float_to_integer_rounds_ties_to_even_and_checks_range() {
        for (input, expected) in [(1.5, 2), (-1.5, -2), (2.5, 2), (-2.5, -2)] {
            let result = Variant::from_float(3, input).unwrap();
            assert_eq!(result.integer().unwrap(), expected);
        }
        for (vt, input) in [
            (3, 2.0f64.powi(31)),
            (20, 2.0f64.powi(63)),
            (21, 2.0f64.powi(64)),
        ] {
            assert!(matches!(Variant::from_float(vt, input), Err(OVERFLOW)));
        }
        assert_eq!(
            Variant::from_float(20, -2.0f64.powi(63))
                .unwrap()
                .integer()
                .unwrap(),
            i128::from(i64::MIN)
        );
        assert!(matches!(
            Variant::from_float(20, f64::INFINITY),
            Err(OVERFLOW)
        ));
        assert!(matches!(Variant::from_float(20, f64::NAN), Err(OVERFLOW)));
    }

    #[test]
    fn integer_to_r4_rounds_directly_without_f64_intermediate() {
        // One integer above the midpoint between two adjacent f32 values.
        // Converting via f64 would round it down to the exact midpoint.
        let number = (1i128 << 62) + (1i128 << 38) + 1;
        let result = Variant::from_integer(R4, number).unwrap();
        assert_eq!(result.value(), u64::from(2.0f32.powi(62).to_bits() + 1));
    }

    #[test]
    fn float_width_and_boolean_coercion_are_bounded() {
        let mut state = Automation::default();
        let mut memory = GuestMemory::new();
        assert!(matches!(
            Variant::from_float(R4, 2.0f64.powi(128)),
            Err(OVERFLOW)
        ));
        assert_eq!(Variant::from_float(BOOL, 0.125).unwrap().value(), 0xffff);
        assert_eq!(Variant::from_float(BOOL, -0.0).unwrap().value(), 0);
        let true_value = Variant::new(BOOL, 0xffff);
        assert_eq!(
            state
                .convert(&mut memory, true_value, R4)
                .unwrap()
                .float()
                .unwrap(),
            -1.0
        );
        assert_eq!(
            Variant::from_float(R4, 1.25).unwrap().float().unwrap(),
            1.25
        );
        let r4 = Variant::new(R4, u64::from(1.25f32.to_bits()));
        assert_eq!(
            state.convert(&mut memory, r4, R8).unwrap().value(),
            1.25f64.to_bits()
        );
        let nan = Variant::new(R8, 0x7ff8_0000_0000_0042);
        assert_eq!(
            state.convert(&mut memory, nan, R8).unwrap().value(),
            nan.value()
        );
        assert!(matches!(
            state.convert(&mut memory, r4, BSTR),
            Err(MISMATCH)
        ));
        let bstr = state.alloc_string(&mut memory, &[b'1', 0]).unwrap();
        assert!(matches!(
            state.convert(&mut memory, Variant::new(BSTR, bstr), R4),
            Err(MISMATCH)
        ));
    }

    #[test]
    fn string_copy_owns_independent_storage_and_clear_releases_it() {
        let mut state = Automation::default();
        let mut memory = GuestMemory::new();
        let original = state
            .alloc_string(&mut memory, &[65, 0, 0, 0, 66, 0])
            .unwrap();
        let copied = state
            .clone_variant(&mut memory, Variant::new(BSTR, original))
            .unwrap();
        assert_ne!(copied.value(), original);
        assert_eq!(
            state.string_bytes(&memory, copied.value()).unwrap(),
            [65, 0, 0, 0, 66, 0]
        );
        state
            .clear(&mut memory, Variant::new(BSTR, original))
            .unwrap();
        assert!(state.string_bytes(&memory, original).is_err());
        assert!(state.string_bytes(&memory, copied.value()).is_ok());
        state.clear(&mut memory, copied).unwrap();
        assert!(state.strings.is_empty());
    }

    #[test]
    fn variant_destination_inside_its_owner_is_rejected() {
        let mut state = Automation::default();
        let mut memory = GuestMemory::new();
        let pointer = state.alloc_string(&mut memory, &[0; 64]).unwrap();
        let variant = Variant::new(BSTR, pointer);
        write(&mut memory, pointer, &variant.0).unwrap();
        assert_eq!(
            state.validate_destination(&memory, pointer, variant),
            Err(INVALID)
        );
        assert_eq!(
            state.validate_release_overlap(&memory, pointer + 24, variant),
            Err(INVALID)
        );
        assert!(state.strings.contains_key(&pointer));
    }

    #[test]
    fn locked_array_clear_refuses_and_copy_has_independent_unlocked_payload() {
        let mut state = Automation::default();
        let mut memory = GuestMemory::new();
        let array = Array {
            vt: 3,
            lower: -2,
            count: 2,
            locks: 1,
            features: FADF_FIXEDSIZE,
        };
        let pointer = state.create_array(&mut memory, array).unwrap();
        write(&mut memory, pointer + 32, &17u32.to_le_bytes()).unwrap();
        let variant = Variant::new(ARRAY | 3, pointer);
        assert_eq!(state.clear(&mut memory, variant), Err(LOCKED));
        let clone = state.clone_variant(&mut memory, variant).unwrap();
        assert_ne!(pointer, clone.value());
        assert_eq!(state.array(clone.value()).unwrap().locks, 0);
        assert_eq!(memory.read_u16(clone.value() + 2).unwrap(), FADF_FIXEDSIZE);
        assert_eq!(memory.read_u32(clone.value() + 32).unwrap(), 17);
        state.clear(&mut memory, clone).unwrap();
        assert_eq!(memory.read_u32(pointer + 32).unwrap(), 17);
    }
}
