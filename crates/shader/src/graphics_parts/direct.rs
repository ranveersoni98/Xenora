// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct AIR 2.7 graphics stages. Both backends consume the same linked
//! exports, including the linker's duplicate location for mixed interpolation.

use super::{
    Architecture, Binary, CompileError, CompiledShader, Export, Float4Input, GraphicsAbi,
    InputRate, LinkedGraphics, Op, PIXEL_ENTRY_POINT, SYNTHETIC_ABI, Stage, VERTEX_ENTRY_POINT,
    VertexFormat, compile_graphics_with_stage_abi_and_enabled_color_targets_uncached as link,
};
use crate::air::{bitcode::Stream, words::Body, wrap_stage};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
pub enum Error {
    UnprobedTarget,
    Frontend(CompileError),
    Unsupported {
        stage: &'static str,
        offset: Option<usize>,
    },
}

#[derive(Debug)]
pub struct Pipeline {
    pub reference: CompiledShader,
    vertex: Vec<u8>,
    fragment: Vec<u8>,
    cache_key: [u8; 32],
    synthetic: bool,
    colors: u8,
    depth: bool,
    streams: Vec<crate::VertexBuffer>,
    constants: Vec<crate::ConstantBuffer>,
    vertex_constants: usize,
}

impl Pipeline {
    pub fn libraries(&self) -> [&[u8]; 2] {
        [&self.vertex, &self.fragment]
    }
    pub fn cache_key(&self) -> [u8; 32] {
        self.cache_key
    }
    pub fn is_synthetic(&self) -> bool {
        self.synthetic
    }
    pub fn streams(&self) -> &[crate::VertexBuffer] {
        &self.streams
    }
    pub fn constants(&self) -> &[crate::ConstantBuffer] {
        &self.constants
    }
    /// Vertex and fragment declarations in their separate binding namespaces.
    pub fn stage_constants(&self) -> (&[crate::ConstantBuffer], &[crate::ConstantBuffer]) {
        self.constants.split_at(self.vertex_constants)
    }
    pub fn color_mask(&self) -> u8 {
        self.colors
    }
    pub fn writes_depth(&self) -> bool {
        self.depth
    }
}

/// Observations for one device and OS. Compute library acceptance alone
/// cannot establish support for graphics stage linkage.
#[derive(Default, Debug, Clone, Copy)]
pub struct Target {
    pub apple_family: u32,
    pub graphics_readback_passed: bool,
}

/// Fixed program for the device owner's load, link and readback check.
pub fn probe() -> Result<Pipeline, Error> {
    emit(
        link(
            Architecture::Gfx1030,
            include_bytes!("../../../../fixtures/rdna2/x9-varying-vs.bin"),
            include_bytes!("../../../../fixtures/rdna2/x9-varying-ps.bin"),
            &SYNTHETIC_ABI,
            &SYNTHETIC_ABI,
            None,
        )
        .map_err(Error::Frontend)?,
        &SYNTHETIC_ABI,
        &SYNTHETIC_ABI,
        7,
    )
}

impl Target {
    pub fn compile(self, arch: Architecture, vs: &[u8], ps: &[u8]) -> Result<Pipeline, Error> {
        self.compile_with_stage_abi(arch, vs, ps, &SYNTHETIC_ABI, &SYNTHETIC_ABI, None)
    }

    pub fn compile_with_stage_abi(
        self,
        arch: Architecture,
        vs: &[u8],
        ps: &[u8],
        vertex: &GraphicsAbi,
        pixel: &GraphicsAbi,
        targets: Option<u8>,
    ) -> Result<Pipeline, Error> {
        if self.apple_family < 7 || !self.graphics_readback_passed {
            return Err(Error::UnprobedTarget);
        }
        emit(
            link(arch, vs, ps, vertex, pixel, targets).map_err(Error::Frontend)?,
            vertex,
            pixel,
            self.apple_family,
        )
    }
}

fn emit(
    linked: LinkedGraphics,
    vs: &GraphicsAbi,
    ps: &GraphicsAbi,
    family: u32,
) -> Result<Pipeline, Error> {
    let vertex = module(&linked, Stage::Vertex)?;
    let fragment = module(&linked, Stage::Pixel)?;
    let mut hash = Sha256::new();
    hash.update(b"xenora/air27/mtlb28/graphics-v2");
    hash.update(family.to_le_bytes());
    for bytes in [&vertex, &fragment] {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let colors = linked
        .pixel
        .colors
        .iter()
        .enumerate()
        .fold(0u8, |mask, (i, c)| mask | (u8::from(c.is_some()) << i));
    Ok(Pipeline {
        reference: linked.reference,
        vertex,
        fragment,
        cache_key: hash.finalize().into(),
        synthetic: vs.is_synthetic() && ps.is_synthetic(),
        colors,
        depth: linked.pixel.depth.is_some(),
        streams: vs.vertex_buffers.clone(),
        vertex_constants: vs.constant_buffers.len(),
        constants: vs
            .constant_buffers
            .iter()
            .chain(&ps.constant_buffers)
            .copied()
            .collect(),
    })
}

// Keep scalar IDs identical to the shared arithmetic emitter's type table.
const WORD: u64 = 1;
const WIDE: u64 = 2;
const FLOAT: u64 = 9;
const VECTOR: u64 = 10;
const DEVICE: u64 = 4;
const CONSTANT: u64 = 5;
const RESULT: u64 = 11;
const FUNCTION: u64 = 12;
const ENTRY: u64 = 13;

// A load is contiguous only within one buffer, address space, step rate
// and stride. Collect requested words first: a partial attribute at the
// end of a stream must never cause a speculative fourth word read.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Address {
    slot: u8,
    stride: Option<u32>,
    instance: bool,
    word: u32,
}

impl Address {
    fn from_op(op: Op) -> Option<Self> {
        Some(match op {
            Op::VertexInput(input, component) => Self {
                slot: slot(input),
                stride: Some(4),
                instance: false,
                word: component.into(),
            },
            Op::VertexAttribute {
                buffer,
                stride,
                offset,
                format,
                component,
                step_rate,
            } => Self {
                slot: buffer,
                stride: Some(stride / 4),
                instance: step_rate == InputRate::PerInstance,
                word: attribute_word(offset, format, component),
            },
            Op::UniformConstant { slot, word } | Op::BufferLoad { slot, word } => Self {
                slot,
                stride: None,
                instance: false,
                word,
            },
            _ => return None,
        })
    }
}

fn coalesce_loads(
    body: &mut Body<'_>,
    words: &BTreeMap<u32, u64>,
    arg: impl Fn(Input) -> u64,
    loads: BTreeSet<Address>,
) -> BTreeMap<Address, u64> {
    let mut pending = loads.into_iter().peekable();
    let mut result = BTreeMap::new();
    while let Some(start) = pending.next() {
        let mut width = 1;
        while width < 4
            && start
                .word
                .checked_add(width)
                .is_some_and(|word| pending.next_if_eq(&Address { word, ..start }).is_some())
        {
            width += 1;
        }
        let index = if let Some(stride) = start.stride {
            let id = arg(if start.instance {
                Input::Instance
            } else {
                Input::Vertex
            });
            let base = body.emit(2, vec![id, words[&stride], 2], &[0, 1]);
            body.emit(2, vec![base, words[&start.word], 0], &[0, 1])
        } else {
            words[&start.word]
        };
        let constant = start.stride.is_none();
        let pointer = arg(Input::Buffer(start.slot, constant));
        if width == 1 {
            result.insert(start, load(body, pointer, index));
            continue;
        }
        let wide = body.emit(3, vec![index, WIDE, 1], &[0]);
        let ptr = body.emit(43, vec![0, WORD, pointer, wide], &[2, 3]);
        let vector = ENTRY + 1 + 3 * u64::from(width - 2);
        let typed = body.emit(3, vec![ptr, vector + 1 + u64::from(constant), 11], &[0]);
        // LLVM alignment code 3 = four bytes, including unaligned float3.
        let packed = body.emit(20, vec![typed, vector, 3, 0], &[0]);
        for lane in 0..width {
            let scalar = body.emit(6, vec![packed, words[&lane]], &[0, 1]);
            result.insert(
                Address {
                    word: start.word + lane,
                    ..start
                },
                scalar,
            );
        }
    }
    result
}

#[test]
fn vector_reads_stop_at_gaps_and_buffer_boundaries() {
    let words = (0..=12).map(|n| (n, u64::from(n) + 1)).collect();
    let mut body = Body::new(16, &words);
    let address = |slot, word| Address {
        slot,
        stride: None,
        instance: false,
        word,
    };
    let reads = [0, 1, 3, 4, 5, 7, 8, 9, 10]
        .map(|word| address(0, word))
        .into_iter()
        .chain([address(1, 11)])
        .collect();
    let values = coalesce_loads(
        &mut body,
        &words,
        |input| match input {
            Input::Buffer(slot, true) => 14 + u64::from(slot),
            _ => panic!("unexpected argument"),
        },
        reads,
    );
    assert_eq!(values.len(), 10);
    let sum = values
        .into_values()
        .reduce(|a, b| body.emit(2, vec![a, b, 0], &[0, 1]))
        .unwrap();
    body.emit(10, vec![sum], &[0]);
    let mut types: Vec<_> = body
        .schedule()
        .into_iter()
        .filter(|(code, _)| *code == 20)
        .map(|(_, args)| args[1])
        .collect();
    types.sort_unstable();
    assert_eq!(types, [WORD, 14, 17, 20]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Input {
    Vertex,
    Instance,
    Buffer(u8, bool),    // slot, constant address space
    Parameter(u8, bool), // location, flat
}

enum Output {
    Position,
    Parameter(u8),
    Color(u8),
    Depth,
}

struct Interface<'a> {
    inputs: Vec<Input>,
    outputs: Vec<(Output, &'a Export)>,
}

impl Interface<'_> {
    fn max_index(&self) -> u32 {
        self.inputs
            .iter()
            .fold(7.max(self.inputs.len() as u32), |max, input| match input {
                Input::Buffer(slot, _) => max.max(u32::from(*slot)),
                _ => max,
            })
    }

    fn bind(&mut self, input: Input) {
        if !self.inputs.contains(&input) {
            self.inputs.push(input);
        }
    }
}

fn module(linked: &LinkedGraphics, stage: Stage) -> Result<Vec<u8>, Error> {
    let mut io = Interface {
        inputs: vec![],
        outputs: vec![],
    };
    let (ir, name, kind) = match stage {
        Stage::Vertex => {
            io.bind(Input::Vertex);
            if let Some(pos) = &linked.vertex.position {
                io.outputs.push((Output::Position, pos));
            }
            for (i, export) in linked.vertex.parameters.iter().enumerate() {
                if let Some(export) = export {
                    io.outputs.push((Output::Parameter(i as u8), export));
                    if linked.split_attribute == Some(i as u8) {
                        io.outputs.push((Output::Parameter(8), export));
                    }
                }
            }
            (&linked.vertex, VERTEX_ENTRY_POINT, 0)
        }
        Stage::Pixel => {
            for (i, export) in linked.pixel.colors.iter().enumerate() {
                if let Some(export) = export {
                    io.outputs.push((Output::Color(i as u8), export));
                }
            }
            if let Some(depth) = &linked.pixel.depth {
                io.outputs.push((Output::Depth, depth));
            }
            (&linked.pixel, PIXEL_ENTRY_POINT, 1)
        }
    };
    let parameter = |i| {
        Input::Parameter(
            i,
            linked.split_attribute != Some(i) && linked.flat_attributes & (1u16 << i) != 0,
        )
    };
    let mut words = BTreeMap::new();
    let mut loads = BTreeSet::new();
    for &(_, op) in &ir.values {
        if let Some(address) = Address::from_op(op) {
            loads.insert(address);
        }
        match op {
            Op::VertexInput(input, _) => io.bind(Input::Buffer(slot(input), false)),
            Op::VertexAttribute {
                buffer,
                stride,
                offset,
                component,
                step_rate,
                format,
            } => {
                if step_rate == InputRate::PerInstance {
                    io.bind(Input::Instance);
                }
                io.bind(Input::Buffer(buffer, false));
                words.insert(stride / 4, 0);
                words.insert(attribute_word(offset, format, component), 0);
            }
            Op::UniformConstant { slot, word } | Op::BufferLoad { slot, word } => {
                io.bind(Input::Buffer(slot, true));
                words.insert(word, 0);
            }
            Op::Interpolate(i, _) => io.bind(parameter(i)),
            Op::InterpolateFlat(..) => io.bind(Input::Parameter(8, true)),
            Op::Constant(bits) => {
                words.insert(bits, 0);
            }
            _ => {}
        }
    }
    // Masks and bounds used by the shared word arithmetic and conversion routines.
    for n in [
        127,
        255,
        (-127i32) as u32,
        0xffff,
        0xffffff,
        0x55555555,
        0x33333333,
        0x0f0f0f0f,
        0x00ff00ff,
        0xffffff80,
        0x7fffffff,
        0x80000000,
        0x3f800000,
        0x4f000000,
        0x4f800000,
        0x7f800000,
        u32::MAX,
    ] {
        words.insert(n, 0);
    }
    for n in 0..=io.max_index().max(32) {
        words.insert(n, 0);
    }
    for (i, id) in words.values_mut().enumerate() {
        *id = i as u64 + 1;
    }
    let undef_vec = words.len() as u64 + 1;
    let undef_result = undef_vec + 1;
    let first = undef_result + 1;
    let arg = |input| {
        first
            + io.inputs
                .iter()
                .position(|&v| v == input)
                .expect("collected input") as u64
    };
    let mut body = Body::new(first + io.inputs.len() as u64, &words);
    let loads = coalesce_loads(&mut body, &words, arg, loads);
    let mut values = Vec::with_capacity(ir.values.len());
    for &(offset, op) in &ir.values {
        let unsupported = Error::Unsupported {
            stage: stage.name(),
            offset,
        };
        let value = match op {
            Op::Constant(bits) => words[&bits],
            Op::VertexInput(..)
            | Op::VertexAttribute { .. }
            | Op::UniformConstant { .. }
            | Op::BufferLoad { .. } => {
                let word = loads[&Address::from_op(op).ok_or(unsupported)?];
                if let Op::VertexAttribute {
                    format, component, ..
                } = op
                {
                    attribute(&mut body, &words, word, format, component)
                } else {
                    word
                }
            }
            Op::Interpolate(i, c) | Op::InterpolateFlat(i, c) => {
                let input = if matches!(op, Op::InterpolateFlat(..)) {
                    Input::Parameter(8, true)
                } else {
                    parameter(i)
                };
                let component = body.emit(6, vec![arg(input), words[&u32::from(c)]], &[0, 1]);
                body.emit(3, vec![component, WORD, 11], &[0])
            }
            Op::Unary(operator, a) => body.unary(operator, values[a.0]).ok_or(unsupported)?,
            Op::ScalarAlu(op, a, b) => {
                use xenora_decoder::{ScalarAluOp as S, VectorBinary as B};
                let mut right = values[b.0];
                let kind = match op {
                    S::AddU32 | S::AddI32 => B::Add,
                    S::SubU32 | S::SubI32 => B::Sub,
                    S::LshlB32 => B::ShiftLeft,
                    S::LshrB32 => B::ShiftRight,
                    S::AshrI32 => B::ArithmeticShiftRight,
                    S::AndB32 | S::NandB32 => B::And,
                    S::OrB32 | S::NorB32 => B::Or,
                    S::Andn2B32 | S::Orn2B32 => {
                        right = body.invert(right);
                        if op == S::Andn2B32 { B::And } else { B::Or }
                    }
                    S::XorB32 => B::Xor,
                    S::XnorB32 => B::Xnor,
                    S::MulI32 => B::MulUnsigned,
                    S::MulHiU32 => B::MulHiUnsigned,
                    S::MulHiI32 => B::MulHiSigned,
                    S::MinU32 => B::MinUnsigned,
                    S::MaxU32 => B::MaxUnsigned,
                    S::MinI32 => B::MinSigned,
                    S::MaxI32 => B::MaxSigned,
                    _ => return Err(unsupported),
                };
                let result = body.binary(kind, values[a.0], right).ok_or(unsupported)?;
                if matches!(op, S::NandB32 | S::NorB32) {
                    body.invert(result)
                } else {
                    result
                }
            }
            Op::IntEquality(a, b) => {
                let test = body.emit(28, vec![values[a.0], values[b.0], 32], &[0, 1]);
                body.emit(29, vec![words[&0x3f800000], words[&0], test], &[0, 1, 2])
            }
            Op::F32Predicate(op, a, b) => {
                use xenora_decoder::VectorCompareOp::*;
                // LLVM FCmp predicates, preserving the reference's ordered
                // less-or-greater and its unordered negations.
                let pred = match op {
                    CmpFF32 => 0,
                    CmpEqF32 => 1,
                    CmpGtF32 => 2,
                    CmpGeF32 => 3,
                    CmpLtF32 => 4,
                    CmpLeF32 => 5,
                    CmpLgF32 | CmpNeqF32 => 6,
                    CmpOF32 => 7,
                    CmpUF32 => 8,
                    CmpNlgF32 => 9,
                    CmpNleF32 => 10,
                    CmpNltF32 => 11,
                    CmpNgeF32 => 12,
                    CmpNgtF32 => 13,
                    _ => return Err(unsupported),
                };
                let [left, right] =
                    [a, b].map(|v| body.emit(3, vec![values[v.0], FLOAT, 11], &[0]));
                let test = body.emit(28, vec![left, right, pred], &[0, 1]);
                body.emit(29, vec![words[&0x3f800000], words[&0], test], &[0, 1, 2])
            }
            Op::LaneSelect(p, a, b) => {
                // IEEE nonzero including NaNs, with both signed zeros false.
                let magnitude = body.emit(2, vec![values[p.0], words[&0x7fffffff], 10], &[0, 1]);
                let test = body.emit(28, vec![magnitude, words[&0], 33], &[0, 1]);
                body.emit(29, vec![values[b.0], values[a.0], test], &[0, 1, 2])
            }
            Op::Binary(Binary::Vector(operator), a, b) | Op::IntegerBinary(operator, a, b)
                if !operator.is_f16() && !operator.is_pack_f16() =>
            {
                body.binary(operator, values[a.0], values[b.0])
                    .ok_or(unsupported)?
            }
            Op::IntegerTernary(operator, a, b, c) => body
                .ternary(operator, values[a.0], values[b.0], values[c.0])
                .ok_or(unsupported)?,
            Op::F32SourceModifier(source, abs, neg) => {
                let mut bits = values[source.0];
                if abs {
                    bits = body.emit(2, vec![bits, words[&0x7fffffff], 10], &[0, 1]);
                }
                if neg {
                    bits = body.emit(2, vec![bits, words[&0x80000000], 12], &[0, 1]);
                }
                bits
            }
            _ => return Err(unsupported),
        };
        values.push(value);
    }
    let mut result = undef_result;
    for (field, (output, export)) in io.outputs.iter().enumerate() {
        let mut value = undef_vec;
        if matches!(output, Output::Depth) {
            value = body.emit(3, vec![values[export.values[0].0], FLOAT, 11], &[0]);
        } else {
            for (component, source) in export.values.iter().enumerate() {
                let float = body.emit(3, vec![values[source.0], FLOAT, 11], &[0]);
                value = body.emit(
                    7,
                    vec![value, float, words[&(component as u32)]],
                    &[0, 1, 2],
                );
            }
        }
        result = body.emit(27, vec![result, value, field as u64], &[0, 1]);
    }
    body.emit(10, vec![result], &[0]);
    let mut stream = Stream::default();
    stream.bytes.extend(b"BC\xc0\xde");
    stream.block(2, 8, |s| {
        s.record(1, &[2]);
        s.block(3, 17, |s| {
            s.record(1, &[23]);
            s.record(2, &[]);
            s.record(7, &[32]);
            s.record(7, &[64]);
            // The float vector must follow its element definition.
            s.record(7, &[8]);
            s.record(8, &[WORD, 1]);
            s.record(8, &[WORD, 2]);
            s.record(7, &[1]);
            s.record(10, &[]);
            s.record(7, &[16]);
            s.record(3, &[]);
            s.record(12, &[4, FLOAT]);
            let mut fields = vec![0];
            fields.extend(io.outputs.iter().map(|(o, _)| if matches!(o, Output::Depth) { FLOAT } else { VECTOR }));
            s.record(18, &fields);
            let mut signature = vec![0, RESULT];
            signature.extend(io.inputs.iter().map(|i| match i {
                Input::Vertex | Input::Instance => WORD,
                Input::Parameter(..) => VECTOR,
                Input::Buffer(_, false) => DEVICE,
                Input::Buffer(_, true) => CONSTANT,
            }));
            s.record(21, &signature);
            s.record(8, &[FUNCTION, 0]);
            for width in 2..=4 {
                let vector = ENTRY + 1 + 3 * (width - 2);
                s.record(12, &[width, WORD]);
                s.record(8, &[vector, 1]);
                s.record(8, &[vector, 2]);
            }
        });
        s.text(2, "air64_v27-apple-macosx15.0.0");
        s.text(3, "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32");
        let mut function = [0; 21];
        function[1] = name.len() as u64;
        function[2] = FUNCTION;
        s.record(8, &function);
        s.block(3, 11, |s| {
            s.record(1, &[WORD]);
            for &bits in words.keys() {
                let n = bits as i32;
                s.record(4, &[u64::from(n.unsigned_abs()) * 2 + u64::from(n < 0)]);
            }
            for ty in [VECTOR, RESULT] {
                s.record(1, &[ty]);
                s.record(3, &[]);
            }
        });
        s.block(3, 15, |s| metadata(s, stage, &io, &words));
        s.block(3, 12, |s| {
            s.record(1, &[1]);
            for (code, args) in body.schedule() { s.record(code, &args); }
        });
    });
    stream.block(2, 23, |s| s.names(name));
    Ok(wrap_stage(&stream.bytes, name, kind))
}

fn slot(input: Float4Input) -> u8 {
    match input {
        Float4Input::Position => 0,
        Float4Input::Color => 1,
    }
}

// Unnamed metadata operands are one-based. Named metadata references
// use zero-based IDs and are written only after all nodes are complete.
fn metadata(s: &mut Stream, stage: Stage, io: &Interface<'_>, words: &BTreeMap<u32, u64>) {
    let mut next = 0;
    let mut item = |code, fields: &[u64]| {
        s.record(code, fields);
        next += 1;
        next
    };
    let entry = item(2, &[ENTRY, 0]);
    let numbers: Vec<_> = (0..=io.max_index())
        .map(|n| item(2, &[WORD, words[&n]]))
        .collect();
    let mut text = |value: &str| item(1, &value.bytes().map(u64::from).collect::<Vec<_>>());
    let ty = text("air.arg_type_name");
    let name = text("air.arg_name");
    let float4 = text("float4");
    let float = text("float");
    let uint = text("uint");
    let pointer = text("uint*");
    let position = text("air.position");
    let invariant = text("air.invariant");
    let varying = text("air.vertex_output");
    let interpolant = text("air.fragment_input");
    let flat = text("air.flat");
    let perspective = text("air.perspective");
    let center = text("air.center");
    let color = text("air.render_target");
    let depth = text("air.depth");
    let qualifier = text("air.depth_qualifier");
    let any = text("air.any");
    let vertex = text("air.vertex_id");
    let instance = text("air.instance_id");
    let buffer = text("air.buffer");
    let location = text("air.location_index");
    let space = text("air.address_space");
    let read = text("air.read");
    let language = text("Metal");
    let strict = text("air.compile.fast_math_disable");
    let mut outputs = vec![];
    for (output, _) in &io.outputs {
        let (mut fields, label) = match output {
            Output::Position => (vec![position, invariant, ty, float4], "position".into()),
            Output::Parameter(i) => (
                vec![varying, text(&format!("user(locn{i})")), ty, float4],
                format!("parameter{i}"),
            ),
            Output::Color(i) => (
                vec![color, numbers[*i as usize], numbers[0], ty, float4],
                format!("color{i}"),
            ),
            Output::Depth => (vec![depth, qualifier, any, ty, float], "depth".into()),
        };
        fields.extend([name, text(&label)]);
        outputs.push(fields);
    }
    let mut inputs = vec![];
    for (i, &input) in io.inputs.iter().enumerate() {
        let mut fields = vec![numbers[i]];
        match input {
            Input::Vertex => fields.extend([vertex, ty, uint, name, text("vertex_id")]),
            Input::Instance => fields.extend([instance, ty, uint, name, text("instance_id")]),
            Input::Buffer(slot, constant) => fields.extend([
                buffer,
                location,
                numbers[slot as usize],
                numbers[1],
                read,
                space,
                numbers[1 + usize::from(constant)],
                ty,
                pointer,
                name,
                text(&format!("buffer{slot}")),
            ]),
            Input::Parameter(index, is_flat) => fields.extend([
                interpolant,
                text(&format!("user(locn{index})")),
                center,
                if is_flat { flat } else { perspective },
                ty,
                float4,
                name,
                text(&format!("parameter{index}")),
            ]),
        }
        inputs.push(fields);
    }
    let mut list = |nodes: Vec<Vec<u64>>| {
        let ids: Vec<_> = nodes.iter().map(|fields| item(3, fields)).collect();
        item(3, &ids)
    };
    let results = list(outputs);
    let arguments = list(inputs);
    let root = item(3, &[entry, results, arguments]);
    let version = item(3, &[numbers[2], numbers[7], numbers[0]]);
    let metal = item(3, &[language, numbers[3], numbers[2], numbers[0]]);
    let options = item(3, &[strict]);
    for (key, node) in [
        ("air.version", version),
        ("air.language_version", metal),
        ("air.compile_options", options),
        (
            if stage == Stage::Vertex {
                "air.vertex"
            } else {
                "air.fragment"
            },
            root,
        ),
    ] {
        s.text(4, key);
        s.record(10, &[node - 1]);
    }
}

fn load(body: &mut Body<'_>, pointer: u64, index: u64) -> u64 {
    let wide = body.emit(3, vec![index, WIDE, 1], &[0]);
    let ptr = body.emit(43, vec![0, WORD, pointer, wide], &[2, 3]);
    body.emit(20, vec![ptr, WORD, 3, 0], &[0])
}

fn attribute_word(offset: u32, format: VertexFormat, component: u8) -> u32 {
    offset / 4
        + if format.is_packed_rgba8() {
            0
        } else {
            u32::from(component)
        }
}

fn attribute(
    body: &mut Body<'_>,
    words: &BTreeMap<u32, u64>,
    word: u64,
    format: VertexFormat,
    component: u8,
) -> u64 {
    if !format.is_packed_rgba8() {
        return word;
    }
    let shifted = body.emit(
        2,
        vec![word, words[&(8 * u32::from(component))], 8],
        &[0, 1],
    );
    let byte = body.emit(3, vec![shifted, 3, 0], &[0]); // truncate to i8
    let signed = matches!(format, VertexFormat::Sint8x4 | VertexFormat::Snorm8x4);
    let mut value = body.emit(3, vec![byte, WORD, if signed { 2 } else { 1 }], &[0]);
    if matches!(format, VertexFormat::Sint8x4 | VertexFormat::Uint8x4) {
        return value;
    }
    if signed {
        // Both -128 and -127 normalize to exactly -1.
        let min = words[&((-127i32) as u32)];
        let below = body.emit(28, vec![value, min, 40], &[0, 1]);
        value = body.emit(29, vec![min, value, below], &[0, 1, 2]);
    }
    let numerator = body.emit(3, vec![value, FLOAT, 6], &[0]);
    let denominator = body.emit(
        3,
        vec![words[&if signed { 127 } else { 255 }], FLOAT, 6],
        &[0],
    );
    let normalized = body.emit(2, vec![numerator, denominator, 4], &[0, 1]);
    body.emit(3, vec![normalized, WORD, 11], &[0])
}
