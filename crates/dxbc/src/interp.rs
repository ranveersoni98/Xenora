// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded reference execution for the synthetic SM5 buffer and triangle contracts.

use crate::DxbcError;
use crate::decode::{
    ComponentSelection, Instruction, Operand, OperandModifier, Shader, ShaderStage,
};

const MAX_TEMPS: usize = 256;
const MAX_GROUP: usize = 256;
const MAX_TGSM_WORDS: usize = 8192;
const MAX_WORDS: usize = 65536;
pub(crate) const MAX_STEPS: usize = 4096;
const MAX_INSTRUCTIONS: usize = 4096;
const MAX_TOTAL_STEPS: usize = 16 * 1024 * 1024;
pub(crate) const LOOP_LIMIT: usize = 256;
type Word4 = [u32; 4];

pub(crate) fn error(instruction: &Instruction, message: &str) -> DxbcError {
    DxbcError::new(instruction.offset, message)
}

pub(crate) fn literal_index(operand: &Operand, index: usize) -> Option<usize> {
    let index = operand.indices.get(index)?;
    if index.relative.is_some() {
        return None;
    }
    usize::try_from(index.immediate?).ok()
}

pub(crate) fn mask(operand: &Operand) -> u8 {
    match operand.components {
        ComponentSelection::Mask(mask) => mask,
        ComponentSelection::Select(component) => 1 << component,
        ComponentSelection::Scalar => 1,
        _ => 15,
    }
}

pub(crate) fn channels(operand: &Operand) -> [usize; 4] {
    match operand.components {
        ComponentSelection::Swizzle(components) => components.map(usize::from),
        ComponentSelection::Select(component) => [usize::from(component); 4],
        ComponentSelection::Scalar => [0; 4],
        _ => [0, 1, 2, 3],
    }
}

pub(crate) fn declaration(opcode: u16) -> bool {
    matches!(opcode, 88..=106 | 155..=162)
}

pub(crate) fn arity(opcode: u16) -> Option<usize> {
    Some(match opcode {
        2 | 7 | 18 | 21 | 22 | 48 | 58 | 62 | 190 => 0,
        3 | 8 | 13 | 31 => 1,
        26..=28 | 40 | 43 | 54 | 59 | 64..=68 | 75 | 86 | 129 => 2,
        0
        | 1
        | 14..=17
        | 24
        | 29
        | 30
        | 32..=34
        | 36
        | 37
        | 39
        | 41
        | 42
        | 45
        | 49
        | 51
        | 52
        | 56
        | 57
        | 60
        | 77
        | 79
        | 80
        | 83..=85
        | 87
        | 163..=166
        | 169..=171
        | 173..=177 => 3,
        35 | 38 | 50 | 55 | 69 | 81 | 82 | 167 | 168 | 172 => 4,
        71 | 72 => 5,
        _ => return None,
    })
}

pub(crate) fn destinations(opcode: u16) -> usize {
    match opcode {
        38 | 77 | 81 => 2,
        2 | 3 | 7 | 8 | 13 | 18 | 21 | 22 | 31 | 48 | 58 | 62 | 164 | 166 | 168..=177 | 190 => 0,
        _ => 1,
    }
}

pub(crate) fn integer_operands(opcode: u16) -> bool {
    matches!(opcode, 1 | 30 | 32..=43 | 59 | 60 | 79..=85 | 87 | 169..=177)
}

#[derive(Debug)]
pub(crate) struct Layout {
    pub temps: usize,
    pub group: usize,
    pub tgsm: usize,
    pub cbv: usize,
    pub structured: bool,
    pub raw_uav: bool,
    pub structured_uav: bool,
    pub bound_compute: bool,
    pub texture: bool,
    pub sampler: bool,
    pub perspective: bool,
    inputs: [u8; 3],
    outputs: [u8; 2],
    thread_inputs: u64,
    pub jump: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Block {
    If(usize),
    Else(usize),
    Loop(usize),
}

fn validate_operand(
    instruction: &Instruction,
    operand: &Operand,
    layout: &Layout,
    stage: ShaderStage,
    destination: bool,
) -> Result<(), DxbcError> {
    let bad = || error(instruction, "unsupported or undeclared operand");
    let register = literal_index(operand, 0);
    if channels(operand).iter().any(|&channel| channel >= 4) {
        return Err(bad());
    }
    if operand.extensions.iter().any(|value| value & 0x3c000 != 0) {
        return Err(error(
            instruction,
            "minimum-precision and non-uniform operands are unsupported",
        ));
    }
    if operand.kind == 36
        && !matches!(
            operand.components,
            ComponentSelection::Scalar | ComponentSelection::Select(0)
        )
    {
        return Err(bad());
    }
    if destination && !matches!(operand.kind, 0 | 2 | 13) {
        return Err(bad());
    }
    match operand.kind {
        0 if operand.indices.len() == 1 && register.is_some_and(|r| r < layout.temps) => {}
        1 if stage != ShaderStage::Compute
            && operand.indices.len() == 1
            && register.is_some_and(|r| r < if stage == ShaderStage::Vertex { 3 } else { 1 }) => {}
        2 if stage != ShaderStage::Compute
            && operand.indices.len() == 1
            && register.is_some_and(|r| r < if stage == ShaderStage::Vertex { 2 } else { 1 }) => {}
        4 if !destination
            && operand.indices.is_empty()
            && matches!(operand.immediate.len(), 1 | 4) => {}
        6 if layout.sampler && operand.indices.len() == 1 && register == Some(0) => {}
        7 if (layout.structured || layout.texture)
            && operand.indices.len() == 1
            && register == Some(0) => {}
        8 if !destination
            && layout.cbv > 0
            && operand.indices.len() == 2
            && register == Some(0) =>
        {
            if let Some(index) = literal_index(operand, 1) {
                if index >= layout.cbv {
                    return Err(bad());
                }
            } else if let Some(relative) = &operand.indices[1].relative {
                // Permit ordinary temp-register relative indexing, with checked addition.
                if relative.kind != 0
                    || relative.indices.len() != 1
                    || operand.indices[1]
                        .immediate
                        .is_some_and(|value| value > layout.cbv as u64)
                {
                    return Err(bad());
                }
                validate_operand(instruction, relative, layout, stage, false)?;
            } else {
                return Err(bad());
            }
        }
        13 if destination && operand.indices.is_empty() => {}
        30 if (layout.raw_uav || layout.structured_uav)
            && operand.indices.len() == 1
            && register == Some(0) => {}
        31 if layout.tgsm != 0 && operand.indices.len() == 1 && register == Some(0) => {}
        32..=34 | 36 if stage == ShaderStage::Compute && operand.indices.is_empty() => {}
        _ => return Err(bad()),
    }
    if operand.kind == 1 && layout.inputs[register.ok_or_else(bad)?] == 0
        || operand.kind == 2 && layout.outputs[register.ok_or_else(bad)?] == 0
        || matches!(operand.kind, 32..=34 | 36) && layout.thread_inputs & (1 << operand.kind) == 0
    {
        return Err(bad());
    }
    if destination
        && operand.kind == 2
        && mask(operand) & !layout.outputs[register.ok_or_else(bad)?] != 0
    {
        return Err(bad());
    }
    if destination && operand.modifier != OperandModifier::None {
        return Err(bad());
    }
    if destination
        && operand.kind != 13
        && !matches!(
            operand.components,
            ComponentSelection::Mask(1..=15) | ComponentSelection::Scalar
        )
    {
        return Err(bad());
    }
    Ok(())
}

fn declare_register(ins: &Instruction, registers: &mut [u8], kind: u8) -> Result<(), DxbcError> {
    let bad = || error(ins, "invalid or overlapping stage register declaration");
    let operand = ins
        .operands
        .first()
        .filter(|op| op.kind == kind && op.indices.len() == 1)
        .ok_or_else(bad)?;
    let index = literal_index(operand, 0).ok_or_else(bad)?;
    let target = registers.get_mut(index).ok_or_else(bad)?;
    if !matches!(operand.components, ComponentSelection::Mask(1..=15))
        || *target & mask(operand) != 0
    {
        return Err(bad());
    }
    *target |= mask(operand);
    Ok(())
}

pub(crate) fn validate(shader: &Shader) -> Result<Layout, DxbcError> {
    validate_with_profile(shader, false)
}

pub(crate) fn validate_with_profile(
    shader: &Shader,
    bound_compute: bool,
) -> Result<Layout, DxbcError> {
    if shader.instructions.len() > MAX_INSTRUCTIONS {
        return Err(DxbcError::new(0, "shader exceeds instruction count limit"));
    }
    if shader.major != 5
        || shader.minor != 0
        || !matches!(
            shader.stage,
            ShaderStage::Compute | ShaderStage::Vertex | ShaderStage::Pixel
        )
    {
        return Err(DxbcError::new(
            0,
            "execution requires cs_5_0, vs_5_0 or ps_5_0",
        ));
    }
    let mut layout = Layout {
        temps: 0,
        group: 0,
        tgsm: 0,
        cbv: 0,
        structured: false,
        raw_uav: false,
        structured_uav: false,
        bound_compute,
        texture: false,
        sampler: false,
        perspective: true,
        inputs: [0; 3],
        outputs: [0; 2],
        thread_inputs: 0,
        jump: vec![0; shader.instructions.len()],
    };
    let mut stack = Vec::new();
    let mut body = false;
    let mut seen_temps = false;
    let mut returned = false;
    for (pc, ins) in shader.instructions.iter().enumerate() {
        if declaration(ins.opcode) {
            if body {
                return Err(error(ins, "declaration after executable code"));
            }
            if !ins.extensions.is_empty() || ins.operands.iter().any(|op| !op.extensions.is_empty())
            {
                return Err(error(ins, "unsupported declaration extension"));
            }
            let operand = ins.operands.first();
            let slot_zero =
                |kind| operand.is_some_and(|op| op.kind == kind && literal_index(op, 0) == Some(0));
            match ins.opcode {
                104 if !seen_temps && ins.data.len() == 1 && ins.data[0] as usize <= MAX_TEMPS => {
                    layout.temps = ins.data[0] as usize;
                    seen_temps = true;
                }
                155 if shader.stage == ShaderStage::Compute
                    && layout.group == 0
                    && ins.data.len() == 3
                    && ins.data[1..] == [1, 1]
                    && (1..=MAX_GROUP as u32).contains(&ins.data[0]) =>
                {
                    layout.group = ins.data[0] as usize
                }
                159 if shader.stage == ShaderStage::Compute
                    && layout.tgsm == 0
                    && slot_zero(31)
                    && ins.data.len() == 1
                    && ins.data[0] % 4 == 0
                    && (4..=4 * MAX_TGSM_WORDS as u32).contains(&ins.data[0]) =>
                {
                    layout.tgsm = ins.data[0] as usize / 4
                }
                89 if layout.cbv == 0 && shader.stage != ShaderStage::Pixel && slot_zero(8) => {
                    layout.cbv = operand
                        .and_then(|op| literal_index(op, 1))
                        .filter(|&len| (1..=4096).contains(&len))
                        .ok_or_else(|| error(ins, "invalid constant buffer size"))?;
                }
                162 if shader.stage == ShaderStage::Compute
                    && !layout.structured
                    && slot_zero(7)
                    && ins.data.as_slice() == [4] =>
                {
                    layout.structured = true
                }
                157 if shader.stage == ShaderStage::Compute
                    && !layout.raw_uav
                    && !layout.structured_uav
                    && slot_zero(30) =>
                {
                    layout.raw_uav = true
                }
                158 if shader.stage == ShaderStage::Compute
                    && layout.bound_compute
                    && !layout.raw_uav
                    && !layout.structured_uav
                    && slot_zero(30)
                    && operand.is_some_and(|op| op.indices.len() == 1)
                    && ins.controls == 0
                    && ins.data.as_slice() == [4] =>
                {
                    layout.structured_uav = true
                }
                88 if shader.stage == ShaderStage::Pixel
                    && !layout.texture
                    && slot_zero(7)
                    && (ins.controls >> 11) & 31 == 3
                    && ins.data.as_slice() == [0x5555] =>
                {
                    layout.texture = true
                }
                90 if shader.stage == ShaderStage::Pixel
                    && !layout.sampler
                    && slot_zero(6)
                    && ins.controls == 0 =>
                {
                    layout.sampler = true
                }
                98 if shader.stage == ShaderStage::Pixel => {
                    let perspective = match (ins.controls >> 11) & 15 {
                        2 => true,
                        4 => false,
                        _ => return Err(error(ins, "unsupported interpolation mode")),
                    };
                    if layout.inputs[0] != 0 && layout.perspective != perspective {
                        return Err(error(
                            ins,
                            "mixed interpolation modes in one input register",
                        ));
                    }
                    declare_register(ins, &mut layout.inputs[..1], 1)?;
                    layout.perspective = perspective;
                }
                95 if shader.stage == ShaderStage::Vertex => {
                    declare_register(ins, &mut layout.inputs, 1)?
                }
                97 if shader.stage == ShaderStage::Vertex
                    && operand.and_then(|op| literal_index(op, 0)) == Some(2)
                    && ins.data.as_slice() == [8] =>
                {
                    // SV_InstanceID lives in v2 in this execution profile:
                    // v0/v1 carry the vertex attributes.
                    declare_register(ins, &mut layout.inputs, 1)?
                }
                95 if shader.stage == ShaderStage::Compute => {
                    let op = operand
                        .filter(|op| matches!(op.kind, 32..=34 | 36) && op.indices.is_empty())
                        .ok_or_else(|| error(ins, "invalid thread ID declaration"))?;
                    if layout.thread_inputs & (1 << op.kind) != 0 {
                        return Err(error(ins, "duplicate thread ID declaration"));
                    }
                    layout.thread_inputs |= 1 << op.kind;
                }
                101 if shader.stage == ShaderStage::Pixel => {
                    declare_register(ins, &mut layout.outputs[..1], 2)?
                }
                101 if shader.stage == ShaderStage::Vertex
                    && operand.and_then(|op| literal_index(op, 0)) == Some(1) =>
                {
                    declare_register(ins, &mut layout.outputs, 2)?
                }
                103 if shader.stage == ShaderStage::Vertex
                    && operand.and_then(|op| literal_index(op, 0)) == Some(0)
                    && ins.data.as_slice() == [1] =>
                {
                    declare_register(ins, &mut layout.outputs, 2)?
                }
                106 => {}
                _ => {
                    return Err(error(
                        ins,
                        "unsupported declaration in synthetic execution profile",
                    ));
                }
            }
            continue;
        }
        body = true;
        if returned {
            return Err(error(ins, "instructions after final ret"));
        }
        if !ins.extensions.is_empty() || !ins.data.is_empty() {
            return Err(error(
                ins,
                "unsupported instruction extension or trailing data",
            ));
        }
        if arity(ins.opcode) != Some(ins.operands.len()) {
            return Err(error(ins, "unsupported opcode or invalid operand count"));
        }
        let allowed_controls = match ins.opcode {
            3 | 8 | 13 | 31 => 1 << 18,
            190 => 0x7800,
            0 | 14..=17 | 26 | 50..=52 | 54..=56 | 64..=68 | 69 | 72 | 75 | 77 | 129 => 1 << 13,
            _ => 0,
        };
        if ins.controls & !allowed_controls != 0 {
            return Err(error(ins, "unsupported instruction control bits"));
        }
        for (index, operand) in ins.operands.iter().enumerate() {
            validate_operand(
                ins,
                operand,
                &layout,
                shader.stage,
                index < destinations(ins.opcode),
            )?;
        }
        match ins.opcode {
            31 => stack.push(Block::If(pc)),
            18 => {
                let Some(Block::If(start)) = stack.pop() else {
                    return Err(error(ins, "else without matching if"));
                };
                layout.jump[start] = pc + 1;
                stack.push(Block::Else(pc));
            }
            21 => {
                let Some(Block::If(start) | Block::Else(start)) = stack.pop() else {
                    return Err(error(ins, "endif without matching if"));
                };
                layout.jump[start] = pc + 1;
            }
            48 => stack.push(Block::Loop(pc)),
            22 => {
                let Some(Block::Loop(start)) = stack.pop() else {
                    return Err(error(ins, "endloop without matching loop"));
                };
                layout.jump[pc] = start + 1;
                layout.jump[start] = pc + 1;
            }
            2 | 3 | 7 | 8 if !stack.iter().any(|block| matches!(block, Block::Loop(_))) => {
                return Err(error(ins, "loop transfer outside loop"));
            }
            62 if stack.is_empty() => returned = true,
            62 => return Err(error(ins, "ret inside structured block is unsupported")),
            13 if shader.stage != ShaderStage::Pixel => {
                return Err(error(ins, "discard outside pixel stage"));
            }
            190 if shader.stage != ShaderStage::Compute
                || !stack.is_empty()
                || !matches!(ins.controls, 0x1800 | 0x3800 | 0x5800 | 0x7800) =>
            {
                return Err(error(
                    ins,
                    "barriers must be group-wide top-level thread synchronizations",
                ));
            }
            45 | 163..=164 => {
                return Err(error(
                    ins,
                    "typed resource access outside the execution profile",
                ));
            }
            165..=177 if shader.stage != ShaderStage::Compute => {
                return Err(error(ins, "compute resource operation in graphics"));
            }
            69 | 71 | 72 if shader.stage != ShaderStage::Pixel => {
                return Err(error(ins, "sampling outside pixel stage"));
            }
            71 => {
                return Err(error(
                    ins,
                    "comparison sampling outside the point RGBA8 profile",
                ));
            }
            _ => {}
        }
        if stack.len() > 32 {
            return Err(error(ins, "structured control flow depth exceeds 32"));
        }
        if matches!(ins.opcode, 165..=177) {
            let component = |i: usize| &ins.operands[i];
            let valid = match ins.opcode {
                165 => component(2).kind == 31,
                166 => {
                    (component(0).kind == 31 || (component(0).kind == 30 && layout.raw_uav))
                        && mask(component(0)) == 1
                }
                167 => component(3).kind == 7 || (component(3).kind == 30 && layout.structured_uav),
                168 => {
                    component(0).kind == 30
                        && layout.structured_uav
                        && mask(component(0)) == 1
                        && matches!(
                            component(0).components,
                            ComponentSelection::Mask(1) | ComponentSelection::Scalar
                        )
                }
                169..=177 => component(0).kind == 31,
                _ => false,
            };
            if !valid {
                return Err(error(
                    ins,
                    "resource access does not match the bounded binding layout",
                ));
            }
        }
        for (index, operand) in ins.operands.iter().enumerate() {
            let expected_resource = matches!(
                (ins.opcode, index),
                (165, 2) | (166 | 168, 0) | (167, 3) | (169..=177, 0) | (69 | 72, 2 | 3)
            );
            if expected_resource
                && layout.bound_compute
                && matches!(operand.kind, 7 | 30 | 31)
                && operand.modifier != OperandModifier::None
            {
                return Err(error(ins, "resource operand modifier is unsupported"));
            }
            if !expected_resource && matches!(operand.kind, 6 | 7 | 30 | 31) {
                return Err(error(ins, "resource operand in a numeric position"));
            }
        }
        if matches!(ins.opcode, 69 | 72) && (ins.operands[2].kind != 7 || ins.operands[3].kind != 6)
        {
            return Err(error(ins, "sample requires t0 and s0"));
        }
    }
    if !stack.is_empty() || !returned || (shader.stage == ShaderStage::Compute && layout.group == 0)
    {
        return Err(DxbcError::new(
            0,
            "unbalanced or unterminated shader or missing group size",
        ));
    }
    if shader.stage == ShaderStage::Vertex && layout.outputs != [15; 2]
        || shader.stage == ShaderStage::Pixel && layout.outputs[0] != 15
    {
        return Err(DxbcError::new(0, "incomplete graphics output declaration"));
    }
    // Resolve lexical loop targets after every matching endloop is known.
    let mut loops = Vec::new();
    for (pc, ins) in shader.instructions.iter().enumerate() {
        match ins.opcode {
            48 => loops.push(pc),
            22 => {
                loops.pop();
            }
            2 | 3 | 7 | 8 => {
                let start = *loops.last().ok_or_else(|| error(ins, "missing loop"))?;
                layout.jump[pc] = if ins.opcode <= 3 {
                    layout.jump[start]
                } else {
                    layout.jump[start] - 1
                };
            }
            _ => {}
        }
    }
    Ok(layout)
}

fn source_mask(ins: &Instruction, index: usize) -> u8 {
    match ins.opcode {
        2 | 3 | 7 | 8 | 13 | 31 | 165..=177 => 1,
        69 | 72 => {
            if index == 1 {
                3
            } else {
                1
            }
        }
        15..=17 => (1 << (ins.opcode - 13)) - 1,
        _ => ins
            .operands
            .iter()
            .take(destinations(ins.opcode))
            .fold(
                0,
                |used, op| {
                    if op.kind == 13 { used } else { used | mask(op) }
                },
            ),
    }
}

fn float(value: u32) -> f32 {
    f32::from_bits(value)
}
fn signed(value: u32) -> i32 {
    value as i32
}

fn modified(value: u32, modifier: OperandModifier, integer: bool) -> u32 {
    if integer {
        match modifier {
            OperandModifier::None => value,
            OperandModifier::Neg => value.wrapping_neg(),
            OperandModifier::Abs => signed(value).wrapping_abs() as u32,
            OperandModifier::AbsNeg => (signed(value).wrapping_abs() as u32).wrapping_neg(),
        }
    } else {
        match modifier {
            OperandModifier::None => value,
            OperandModifier::Neg => value ^ 0x8000_0000,
            OperandModifier::Abs => value & 0x7fff_ffff,
            OperandModifier::AbsNeg => value | 0x8000_0000,
        }
    }
}

#[derive(Debug)]
struct Invocation {
    temps: Vec<Word4>,
    input: [Word4; 3],
    output: [Word4; 2],
    initialized_temps: Vec<u8>,
    initialized_output: [u8; 2],
    tid: usize,
    pc: usize,
    loops: Vec<usize>,
    steps: usize,
    discarded: bool,
    written: bool,
    sampler: Option<SamplerState>,
}

impl Invocation {
    fn new(layout: &Layout, tid: usize, input: [Word4; 3]) -> Self {
        Self {
            temps: vec![[0; 4]; layout.temps],
            input,
            output: [[0; 4]; 2],
            initialized_temps: vec![0; layout.temps],
            initialized_output: [0; 2],
            tid,
            pc: 0,
            loops: Vec::new(),
            steps: 0,
            discarded: false,
            written: false,
            sampler: None,
        }
    }

    fn read(
        &self,
        instruction: &Instruction,
        operand: &Operand,
        layout: &Layout,
        cbv: &[u32],
        integer: bool,
        needed: u8,
    ) -> Result<Word4, DxbcError> {
        let bad = || {
            error(
                instruction,
                "operand or constant-buffer index out of bounds",
            )
        };
        let index = literal_index(operand, 0).unwrap_or(0);
        let initialized = match operand.kind {
            0 => *self.initialized_temps.get(index).ok_or_else(bad)?,
            1 => *layout.inputs.get(index).ok_or_else(bad)?,
            2 => *self.initialized_output.get(index).ok_or_else(bad)?,
            32..=34 => 7,
            36 => 1,
            _ => 15,
        };
        for (i, channel) in channels(operand).into_iter().enumerate() {
            if needed & (1 << i) != 0 && initialized & (1 << channel) == 0 {
                return Err(error(
                    instruction,
                    "register component read before initialization",
                ));
            }
        }
        let raw = match operand.kind {
            0 => *self.temps.get(index).ok_or_else(bad)?,
            1 => *self.input.get(index).ok_or_else(bad)?,
            2 => *self.output.get(index).ok_or_else(bad)?,
            4 if operand.immediate.len() == 1 => [operand.immediate[0]; 4],
            4 => operand.immediate.as_slice().try_into().map_err(|_| bad())?,
            8 => {
                let index = &operand.indices[1];
                let mut vector = index.immediate.unwrap_or(0);
                if let Some(relative) = &index.relative {
                    vector = vector
                        .checked_add(u64::from(
                            self.read(instruction, relative, layout, cbv, true, 1)?[0],
                        ))
                        .ok_or_else(bad)?;
                }
                let vector = usize::try_from(vector).map_err(|_| bad())?;
                if vector >= layout.cbv {
                    return Err(bad());
                }
                cbv.get(vector * 4..vector * 4 + 4)
                    .ok_or_else(bad)?
                    .try_into()
                    .map_err(|_| bad())?
            }
            32 => [self.tid as u32, 0, 0, 0],
            33 => [(self.tid / layout.group) as u32, 0, 0, 0],
            34 | 36 => [(self.tid % layout.group) as u32, 0, 0, 0],
            _ => return Err(bad()),
        };
        Ok(channels(operand).map(|channel| modified(raw[channel], operand.modifier, integer)))
    }

    fn write(
        &mut self,
        instruction: &Instruction,
        operand: &Operand,
        mut value: Word4,
    ) -> Result<(), DxbcError> {
        if operand.kind == 13 {
            return Ok(());
        }
        let index = literal_index(operand, 0).unwrap_or(0);
        let target = match operand.kind {
            0 => {
                self.initialized_temps[index] |= mask(operand);
                self.temps.get_mut(index)
            }
            2 => {
                self.initialized_output[index] |= mask(operand);
                self.output.get_mut(index)
            }
            _ => None,
        }
        .ok_or_else(|| error(instruction, "invalid destination register"))?;
        if instruction.controls & (1 << 13) != 0 {
            value = value.map(|word| {
                let v = float(word);
                if v.is_nan() {
                    0
                } else {
                    v.clamp(0.0, 1.0).to_bits()
                }
            });
        }
        for component in 0..4 {
            if mask(operand) & (1 << component) != 0 {
                target[component] = value[component];
            }
        }
        Ok(())
    }
}

fn comparison(value: bool) -> u32 {
    if value { u32::MAX } else { 0 }
}

fn alu(op: u16, a: Word4, b: Word4, c: Word4) -> Word4 {
    let scalar = |i: usize| {
        let (x, y, z) = (a[i], b[i], c[i]);
        let (f, g, h) = (float(x), float(y), float(z));
        let (s, t) = (signed(x), signed(y));
        match op {
            0 => (f + g).to_bits(),
            1 => x & y,
            14 => (f / g).to_bits(),
            15..=17 => (0..usize::from(op - 13))
                .map(|j| float(a[j]) * float(b[j]))
                .sum::<f32>()
                .to_bits(),
            24 => comparison(f == g),
            26 => (f - f.floor()).to_bits(),
            27 => f as i32 as u32,
            28 => f as u32,
            29 => comparison(f >= g),
            30 => x.wrapping_add(y),
            32 => comparison(x == y),
            33 => comparison(s >= t),
            34 => comparison(s < t),
            35 | 82 => x.wrapping_mul(y).wrapping_add(z),
            36 => s.max(t) as u32,
            37 => s.min(t) as u32,
            39 => comparison(x != y),
            40 => x.wrapping_neg(),
            41 => x.wrapping_shl(y),
            42 => s.wrapping_shr(y) as u32,
            43 => (s as f32).to_bits(),
            49 => comparison(f < g),
            50 => f.mul_add(g, h).to_bits(),
            51 => f.min(g).to_bits(),
            52 => f.max(g).to_bits(),
            54 => x,
            55 => {
                if x != 0 {
                    y
                } else {
                    z
                }
            }
            56 => (f * g).to_bits(),
            57 => comparison(f != g),
            59 => !x,
            60 => x | y,
            64 => f.round_ties_even().to_bits(),
            65 => f.floor().to_bits(),
            66 => f.ceil().to_bits(),
            67 => f.trunc().to_bits(),
            68 => (1.0 / f.sqrt()).to_bits(),
            75 => f.sqrt().to_bits(),
            79 => comparison(x < y),
            80 => comparison(x >= y),
            83 => x.max(y),
            84 => x.min(y),
            85 => x.wrapping_shr(y),
            86 => (x as f32).to_bits(),
            87 => x ^ y,
            129 => (1.0 / f).to_bits(),
            _ => unreachable!("opcode checked before ALU execution"),
        }
    };
    std::array::from_fn(scalar)
}

/// An immutable normalized RGBA8 texture with point/clamp sampling.
#[derive(Clone, Debug)]
pub struct Texture {
    pub width: usize,
    pub height: usize,
    pub rgba8: Vec<u8>,
}

impl Texture {
    fn validate(&self) -> bool {
        self.width != 0
            && self.height != 0
            && self.width <= 512
            && self.height <= 512
            && self.width * self.height * 4 == self.rgba8.len()
    }

    fn sample(&self, uv: Word4) -> Word4 {
        let x = ((float(uv[0]) * self.width as f32).floor() as usize).min(self.width - 1);
        let y = ((float(uv[1]) * self.height as f32).floor() as usize).min(self.height - 1);
        std::array::from_fn(|component| {
            (f32::from(self.rgba8[(y * self.width + x) * 4 + component]) / 255.0).to_bits()
        })
    }
}

#[derive(PartialEq, Eq)]
enum Stop {
    Barrier,
    Done,
}

fn word_address(instruction: &Instruction, value: u32, len: usize) -> Result<usize, DxbcError> {
    let word = value as usize / 4;
    if !value.is_multiple_of(4) || word >= len {
        return Err(error(instruction, "unaligned or out-of-range byte address"));
    }
    Ok(word)
}

#[derive(Clone, Copy)]
enum SharedAccess {
    Read,
    Write(usize),
    Atomic(u16),
}

#[derive(Default)]
struct Shared {
    words: Vec<u32>,
    access: Vec<Option<SharedAccess>>,
    initialized: Vec<bool>,
}

impl Shared {
    fn new(words: usize) -> Self {
        Self {
            words: vec![0; words],
            access: vec![None; words],
            initialized: vec![false; words],
        }
    }

    fn touch(
        &mut self,
        ins: &Instruction,
        word: usize,
        access: SharedAccess,
    ) -> Result<(), DxbcError> {
        let allowed = match (self.access[word], access) {
            (None, _) | (Some(SharedAccess::Read), SharedAccess::Read) => true,
            (Some(SharedAccess::Write(a)), SharedAccess::Write(b)) => a == b,
            (Some(SharedAccess::Atomic(a)), SharedAccess::Atomic(b)) => a == b && a != 172,
            _ => false,
        };
        if !allowed {
            return Err(error(
                ins,
                "TGSM access conflict without a threadgroup barrier",
            ));
        }
        if matches!(access, SharedAccess::Write(_)) {
            self.initialized[word] = true;
        } else if !self.initialized[word] {
            return Err(error(ins, "TGSM access before initialization"));
        }
        self.access[word] = Some(access);
        Ok(())
    }
}

fn run_until_stop(
    lane: &mut Invocation,
    shader: &Shader,
    layout: &Layout,
    input: &[u32],
    uav: &mut [u32],
    tgsm: &mut Shared,
    texture: Option<&Texture>,
) -> Result<Stop, DxbcError> {
    run_until_stop_bound(lane, shader, layout, input, input, uav, tgsm, texture)
}

#[allow(clippy::too_many_arguments)]
fn run_until_stop_bound(
    lane: &mut Invocation,
    shader: &Shader,
    layout: &Layout,
    input: &[u32],
    structured: &[u32],
    uav: &mut [u32],
    tgsm: &mut Shared,
    texture: Option<&Texture>,
) -> Result<Stop, DxbcError> {
    while let Some(ins) = shader.instructions.get(lane.pc) {
        let pc = lane.pc;
        lane.pc += 1;
        lane.steps += 1;
        if lane.steps > MAX_STEPS {
            return Err(error(ins, "instruction budget exhausted"));
        }
        let op = ins.opcode;
        if declaration(op) {
            continue;
        }
        let src = |lane: &Invocation, index, integer| {
            lane.read(
                ins,
                &ins.operands[index],
                layout,
                input,
                integer,
                source_mask(ins, index),
            )
        };
        let condition = |lane: &Invocation| {
            let v = src(lane, 0, true)?[0] != 0;
            Ok::<_, DxbcError>(v == (ins.controls & (1 << 18) != 0))
        };
        match op {
            2 | 3 => {
                if op == 2 || condition(lane)? {
                    lane.pc = layout.jump[pc];
                    lane.loops.pop();
                }
            }
            7 | 8 => {
                if op == 7 || condition(lane)? {
                    lane.pc = layout.jump[pc];
                }
            }
            13 => {
                if condition(lane)? {
                    lane.discarded = true;
                    return Ok(Stop::Done);
                }
            }
            18 => lane.pc = layout.jump[pc],
            21 | 58 => {}
            22 => {
                let count = lane
                    .loops
                    .last_mut()
                    .ok_or_else(|| error(ins, "missing loop state"))?;
                *count += 1;
                if *count >= LOOP_LIMIT {
                    return Err(error(ins, "loop budget exhausted"));
                }
                lane.pc = layout.jump[pc];
            }
            31 => {
                if !condition(lane)? {
                    lane.pc = layout.jump[pc];
                }
            }
            48 => lane.loops.push(0),
            62 => return Ok(Stop::Done),
            69 | 72 => {
                if op == 72 && float(src(lane, 4, false)?[0]) != 0.0 {
                    return Err(error(ins, "only mip zero is bound"));
                }
                let texture = texture.ok_or_else(|| error(ins, "missing texture"))?;
                let uv = src(lane, 1, false)?;
                let sampled = match lane.sampler {
                    Some(sampler) => raster::sample_bound(texture, uv, sampler)?,
                    None => texture.sample(uv),
                };
                lane.write(
                    ins,
                    &ins.operands[0],
                    channels(&ins.operands[2]).map(|i| sampled[i]),
                )?;
            }
            165 => {
                let address = src(lane, 1, true)?[0];
                let mut value = [0; 4];
                for (i, item) in value.iter_mut().enumerate() {
                    if mask(&ins.operands[0]) & (1 << i) != 0 {
                        let offset = address
                            .checked_add(4 * channels(&ins.operands[2])[i] as u32)
                            .ok_or_else(|| error(ins, "address overflow"))?;
                        let word = word_address(ins, offset, tgsm.words.len())?;
                        tgsm.touch(ins, word, SharedAccess::Read)?;
                        *item = tgsm.words[word];
                    }
                }
                lane.write(ins, &ins.operands[0], value)?;
            }
            166 => {
                let address = src(lane, 1, true)?[0];
                let value = src(lane, 2, true)?[0];
                if ins.operands[0].kind == 31 {
                    let word = word_address(ins, address, tgsm.words.len())?;
                    tgsm.touch(ins, word, SharedAccess::Write(lane.tid))?;
                    tgsm.words[word] = value;
                } else {
                    let word = word_address(ins, address, uav.len())?;
                    if word != lane.tid {
                        return Err(error(ins, "UAV writes must be lane-local"));
                    }
                    uav[word] = value;
                    lane.written = true;
                }
            }
            167 => {
                let index = src(lane, 1, true)?[0] as usize;
                let offset = src(lane, 2, true)?[0];
                let source = if ins.operands[3].kind == 30 {
                    if index != lane.tid {
                        return Err(error(ins, "UAV reads must be lane-local"));
                    }
                    &*uav
                } else {
                    structured
                };
                // The bound structured record is exactly one dword.
                if offset != 0
                    || index >= source.len()
                    || (0..4).any(|i| {
                        mask(&ins.operands[0]) & (1 << i) != 0 && channels(&ins.operands[3])[i] != 0
                    })
                {
                    return Err(error(
                        ins,
                        if ins.operands[3].kind == 30 {
                            "structured UAV access outside one-word record"
                        } else {
                            "structured SRV access outside one-word record"
                        },
                    ));
                }
                lane.write(ins, &ins.operands[0], [source[index]; 4])?;
            }
            168 => {
                let index = src(lane, 1, true)?[0] as usize;
                let offset = src(lane, 2, true)?[0];
                let value = src(lane, 3, true)?[0];
                if offset != 0 || index >= uav.len() {
                    return Err(error(ins, "structured UAV access outside one-word record"));
                }
                if index != lane.tid {
                    return Err(error(ins, "UAV writes must be lane-local"));
                }
                uav[index] = value;
                lane.written = true;
            }
            169..=177 => {
                let address = src(lane, 1, true)?[0];
                let value = src(lane, 2, true)?[0];
                let word = word_address(ins, address, tgsm.words.len())?;
                tgsm.touch(ins, word, SharedAccess::Atomic(op))?;
                let old = tgsm.words[word];
                tgsm.words[word] = match op {
                    169 => old & value,
                    170 => old | value,
                    171 => old ^ value,
                    172 => {
                        if old == value {
                            src(lane, 3, true)?[0]
                        } else {
                            old
                        }
                    }
                    173 => old.wrapping_add(value),
                    174 => signed(old).max(signed(value)) as u32,
                    175 => signed(old).min(signed(value)) as u32,
                    176 => old.max(value),
                    177 => old.min(value),
                    _ => unreachable!(),
                };
            }
            190 => return Ok(Stop::Barrier),
            38 | 77 | 81 => {
                let a = src(lane, 2, integer_operands(op))?;
                let b = if op == 77 {
                    [0; 4]
                } else {
                    src(lane, 3, true)?
                };
                let (high, low) = if op == 77 {
                    (
                        a.map(|v| float(v).sin().to_bits()),
                        a.map(|v| float(v).cos().to_bits()),
                    )
                } else {
                    let product = std::array::from_fn::<_, 4, _>(|i| {
                        if op == 38 {
                            (i64::from(signed(a[i])) * i64::from(signed(b[i]))) as u64
                        } else {
                            u64::from(a[i]) * u64::from(b[i])
                        }
                    });
                    (product.map(|v| (v >> 32) as u32), product.map(|v| v as u32))
                };
                lane.write(ins, &ins.operands[0], high)?;
                lane.write(ins, &ins.operands[1], low)?;
            }
            _ => {
                let mut values = [[0; 4]; 3];
                for (i, value) in values.iter_mut().enumerate().take(ins.operands.len() - 1) {
                    *value = src(lane, i + 1, integer_operands(op))?;
                }
                let value = alu(op, values[0], values[1], values[2]);
                lane.write(ins, &ins.operands[0], value)?;
            }
        }
    }
    Err(DxbcError::new(0, "execution fell off end of shader"))
}

pub(crate) fn validate_dispatch(layout: &Layout, words: usize) -> Result<(), DxbcError> {
    if words == 0
        || words > MAX_WORDS
        || layout.group == 0
        || !words.is_multiple_of(layout.group)
        || layout.cbv * 4 > words
    {
        return Err(DxbcError::new(
            0,
            "dispatch must contain complete 1D threadgroups and the declared CBV",
        ));
    }
    Ok(())
}

/// Execute complete one-dimensional groups. Input words are also the immutable
/// cb0 and t0 apertures; u0 is a separate one-word-per-lane output.
pub fn execute_compute(shader: &Shader, input: &[u32]) -> Result<Vec<u32>, DxbcError> {
    if shader.stage != ShaderStage::Compute {
        return Err(DxbcError::new(0, "expected compute shader"));
    }
    let layout = validate(shader)?;
    validate_dispatch(&layout, input.len())?;
    execute_compute_dispatch(
        shader,
        &layout,
        input,
        input,
        vec![0; input.len()],
        input.len(),
    )
}

/// Validate a bound compute dispatch and return its exact invocation count.
/// The maximum applies independently to the three aperture lengths.
pub(crate) fn validate_bound_dispatch(
    layout: &Layout,
    constant_words: usize,
    structured_words: usize,
    uav_words: usize,
    groups: [u32; 3],
) -> Result<usize, DxbcError> {
    let lanes = (groups[0] as usize)
        .checked_mul(layout.group)
        .filter(|&lanes| (1..=MAX_WORDS).contains(&lanes))
        .ok_or_else(|| DxbcError::new(0, "bound dispatch exceeds lane limit or is empty"))?;
    if groups[1..] != [1, 1]
        || constant_words > MAX_WORDS
        || structured_words > MAX_WORDS
        || uav_words > MAX_WORDS
        || layout.cbv * 4 > constant_words
        || (layout.structured && structured_words == 0)
        || !(layout.raw_uav || layout.structured_uav)
        || lanes > uav_words
    {
        return Err(DxbcError::new(
            0,
            "invalid bound 1D dispatch or aperture extent",
        ));
    }
    Ok(lanes)
}

/// Execute a full 1D dispatch with independent immutable b0/t0 and writable
/// u0 snapshots. Each invocation must write its own dword; unaddressed
/// trailing UAV words retain their initial contents. Structured UAVs admit
/// stride four only, and both their loads and stores must be lane-local.
pub fn execute_compute_bound(
    shader: &Shader,
    constants: &[u32],
    structured: &[u32],
    initial_uav: &[u32],
    groups: [u32; 3],
) -> Result<Vec<u32>, DxbcError> {
    if shader.stage != ShaderStage::Compute {
        return Err(DxbcError::new(0, "expected compute shader"));
    }
    let layout = validate_with_profile(shader, true)?;
    let lanes = validate_bound_dispatch(
        &layout,
        constants.len(),
        structured.len(),
        initial_uav.len(),
        groups,
    )?;
    execute_compute_dispatch(
        shader,
        &layout,
        constants,
        structured,
        initial_uav.to_vec(),
        lanes,
    )
}

fn execute_compute_dispatch(
    shader: &Shader,
    layout: &Layout,
    constants: &[u32],
    structured: &[u32],
    mut output: Vec<u32>,
    lane_count: usize,
) -> Result<Vec<u32>, DxbcError> {
    let mut steps = 0;
    for base in (0..lane_count).step_by(layout.group) {
        let mut tgsm = Shared::new(layout.tgsm);
        let mut lanes: Vec<_> = (base..base + layout.group)
            .map(|id| Invocation::new(layout, id, [[0; 4]; 3]))
            .collect();
        loop {
            let mut stopped = None;
            for lane in &mut lanes {
                let previous = lane.steps;
                let stop = run_until_stop_bound(
                    lane,
                    shader,
                    layout,
                    constants,
                    structured,
                    &mut output,
                    &mut tgsm,
                    None,
                )?;
                steps += lane.steps - previous;
                if steps > MAX_TOTAL_STEPS {
                    return Err(DxbcError::new(0, "dispatch instruction budget exhausted"));
                }
                if let Some(previous) = &stopped {
                    if *previous != stop {
                        return Err(DxbcError::new(0, "divergent barrier"));
                    }
                } else {
                    stopped = Some(stop);
                }
            }
            if stopped == Some(Stop::Done) {
                break;
            }
            tgsm.access.fill(None);
        }
        if lanes.iter().any(|lane| !lane.written) {
            return Err(DxbcError::new(
                0,
                "compute lane left its UAV word unwritten",
            ));
        }
    }
    Ok(output)
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn inclusive(a: [f32; 2], b: [f32; 2]) -> bool {
    let dy = b[1] - a[1];
    dy < 0.0 || (dy == 0.0 && b[0] > a[0])
}

/// Draw one triangle into RGBA8Unorm. Vertex v0 reads the position aperture,
/// v1 reads the auxiliary float4 aperture, which also backs vertex cb0.
/// Vertex o0 is clip position, o1 is the varying feeding pixel v0.
pub fn render_triangle(
    vertex: &Shader,
    pixel: &Shader,
    vertices: &[[f32; 4]; 3],
    auxiliary: &[[f32; 4]; 3],
    [width, height]: [usize; 2],
    clear: [u8; 4],
    texture: Option<&Texture>,
) -> Result<Vec<u8>, DxbcError> {
    if vertex.stage != ShaderStage::Vertex
        || pixel.stage != ShaderStage::Pixel
        || width == 0
        || height == 0
        || width > 512
        || height > 512
        || vertices
            .iter()
            .chain(auxiliary)
            .flatten()
            .any(|value| !value.is_finite())
    {
        return Err(DxbcError::new(0, "invalid triangle input or stage"));
    }
    let vs = validate(vertex)?;
    let ps = validate(pixel)?;
    if vs.cbv > 3 {
        return Err(DxbcError::new(
            0,
            "legacy vertex constant aperture holds three vectors",
        ));
    }
    if texture.is_some_and(|value| !value.validate()) || (ps.texture && texture.is_none()) {
        return Err(DxbcError::new(
            0,
            "missing or malformed point RGBA8 texture",
        ));
    }
    let cbv: Vec<_> = auxiliary.iter().flatten().map(|v| v.to_bits()).collect();
    let mut clip = [[0.0; 4]; 3];
    let mut vary = [[0.0; 4]; 3];
    for i in 0..3 {
        let mut lane = Invocation::new(
            &vs,
            i,
            [
                vertices[i].map(f32::to_bits),
                auxiliary[i].map(f32::to_bits),
                [0; 4],
            ],
        );
        run_until_stop(
            &mut lane,
            vertex,
            &vs,
            &cbv,
            &mut [],
            &mut Shared::default(),
            None,
        )?;
        if lane.initialized_output != [15; 2] {
            return Err(DxbcError::new(0, "vertex output not fully initialized"));
        }
        clip[i] = lane.output[0].map(float);
        vary[i] = lane.output[1].map(float);
        if clip[i].iter().chain(&vary[i]).any(|v| !v.is_finite())
            || clip[i][3] <= 0.0
            || clip[i][2] < 0.0
            || clip[i][2] > clip[i][3]
        {
            return Err(DxbcError::new(
                0,
                "triangle requires finite positive-w vertices inside the depth interval",
            ));
        }
    }
    let screen = clip.map(|v| {
        [
            (v[0] / v[3] + 1.0) * width as f32 * 0.5,
            (1.0 - v[1] / v[3]) * height as f32 * 0.5,
        ]
    });
    let area = edge(screen[0], screen[1], screen[2]);
    let mut pixels = clear.repeat(width * height);
    if area == 0.0 {
        return Ok(pixels);
    }
    let sign = area.signum();
    let mut steps = 0;
    for y in 0..height {
        for x in 0..width {
            let point = [x as f32 + 0.5, y as f32 + 0.5];
            let edges = [
                edge(screen[1], screen[2], point),
                edge(screen[2], screen[0], point),
                edge(screen[0], screen[1], point),
            ];
            let inside = (0..3).all(|i| {
                let a = screen[(i + 1) % 3];
                let b = screen[(i + 2) % 3];
                edges[i] * sign > 0.0
                    || (edges[i] == 0.0
                        && if sign > 0.0 {
                            inclusive(a, b)
                        } else {
                            inclusive(b, a)
                        })
            });
            if !inside {
                continue;
            }
            let mut weights = edges.map(|value| value / area);
            if ps.perspective {
                for i in 0..3 {
                    weights[i] /= clip[i][3];
                }
                let sum = weights.iter().sum::<f32>();
                weights = weights.map(|value| value / sum);
            }
            let values = std::array::from_fn(|component| {
                (0..3)
                    .map(|i| weights[i] * vary[i][component])
                    .sum::<f32>()
                    .to_bits()
            });
            let mut lane = Invocation::new(&ps, 0, [values, [0; 4], [0; 4]]);
            run_until_stop(
                &mut lane,
                pixel,
                &ps,
                &[],
                &mut [],
                &mut Shared::default(),
                texture,
            )?;
            steps += lane.steps;
            if steps > MAX_TOTAL_STEPS {
                return Err(DxbcError::new(0, "render instruction budget exhausted"));
            }
            if !lane.discarded {
                if lane.initialized_output[0] != 15 {
                    return Err(DxbcError::new(0, "pixel output not fully initialized"));
                }
                let color = lane.output[0]
                    .map(|v| (float(v).clamp(0.0, 1.0) * 255.0).round_ties_even() as u8);
                let offset = (y * width + x) * 4;
                pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
    }
    Ok(pixels)
}

#[path = "raster.rs"]
mod raster;
pub use raster::*;
