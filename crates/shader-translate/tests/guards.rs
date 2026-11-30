#[allow(dead_code)]
mod common;

use std::collections::HashMap;

use common::spirv_val;
use rspirv::dr::{Instruction, Operand, load_words};
use rspirv::spirv::Op;
use shader_translate::{ComputeOptions, FloatMode, WINDOW_LIMIT};

fn translate(source: &str, name: &str) -> Vec<u32> {
    let code = rdna::assemble(source, true).unwrap_or_else(|e| panic!("{e:?}\n{source}"));
    let function = shader_ir::lift(&code, false).unwrap_or_else(|e| panic!("{e}\n{source}"));
    let options = ComputeOptions::from_rsrc2(20 << 1, [32, 1, 1], FloatMode::default());
    let spirv = shader_translate::compute(&function, &options)
        .unwrap_or_else(|e| panic!("{name}: {e}\n{function}"));
    spirv_val(&spirv, name);
    spirv
}

fn instructions(spirv: &[u32]) -> Vec<Instruction> {
    let module = load_words(spirv).expect("a well-formed module");
    let mut all = module.types_global_values.clone();
    for function in &module.functions {
        for block in &function.blocks {
            all.extend(block.instructions.iter().cloned());
        }
    }
    all
}

fn definitions(all: &[Instruction]) -> HashMap<u32, &Instruction> {
    all.iter()
        .filter_map(|i| i.result_id.map(|id| (id, i)))
        .collect()
}

fn id(operand: &Operand) -> u32 {
    operand.unwrap_id_ref()
}

/// Every device pointer made from an integer is the heap base plus the result of a select: the guard.
fn assert_every_pointer_is_guarded(spirv: &[u32]) -> usize {
    let all = instructions(spirv);
    let defined = definitions(&all);
    let mut pointers = 0;
    for inst in all.iter().filter(|i| i.class.opcode == Op::ConvertUToPtr) {
        pointers += 1;
        let sum = defined[&id(&inst.operands[0])];
        assert_eq!(
            sum.class.opcode,
            Op::IAdd,
            "a pointer that is not base + offset"
        );
        let offset = defined[&id(&sum.operands[1])];
        assert_eq!(offset.class.opcode, Op::Select, "an unguarded address");
        let zero = defined[&id(&offset.operands[2])];
        assert_eq!(
            zero.class.opcode,
            Op::Constant,
            "the fallback is not a constant"
        );
        assert!(matches!(zero.operands[0], Operand::LiteralBit64(0)));
        let test = defined[&id(&offset.operands[0])];
        assert_eq!(test.class.opcode, Op::ULessThan);
        let limit = defined[&id(&test.operands[1])];
        let Operand::LiteralBit64(limit) = limit.operands[0] else {
            panic!("the limit is not a 64-bit constant");
        };
        assert!(limit <= WINDOW_LIMIT, "{limit:#x} reaches past the window");
        assert!(
            limit > WINDOW_LIMIT - 32,
            "{limit:#x} leaves window unreadable"
        );
    }
    pointers
}

#[test]
fn every_address_a_program_forms_is_guarded() {
    let spirv = translate(
        "s_load_dwordx4 s[4:7], s[2:3], 0x40
         s_load_dwordx2 s[8:9], s[2:3], 0x10
         s_waitcnt lgkmcnt(0)
         s_buffer_load_dwordx4 s[12:15], s[4:7], 0x20
         v_lshlrev_b32_e32 v1, 2, v0
         global_load_dword v2, v1, s[8:9]
         global_load_dwordx4 v[4:7], v1, s[8:9] offset:16
         buffer_load_dword v3, v1, s[4:7], 0 offen
         s_waitcnt vmcnt(0)
         global_store_dword v1, v2, s[8:9]
         buffer_store_dword v3, v1, s[4:7], 0 offen
         buffer_atomic_add v2, v1, s[4:7], 0 offen
         s_endpgm",
        "guard_all_addresses",
    );
    assert!(assert_every_pointer_is_guarded(&spirv) >= 6);
}

#[test]
fn a_texture_program_bounds_its_table_and_slot_reads() {
    let spirv = translate(
        "s_load_dwordx8 s[8:15], s[2:3], 0x0
         s_load_dwordx4 s[16:19], s[2:3], 0x20
         s_waitcnt lgkmcnt(0)
         v_mov_b32_e32 v10, 0
         v_mov_b32_e32 v11, 0
         image_sample_lz v[4:7], v[10:11], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D
         s_waitcnt vmcnt(0)
         s_endpgm",
        "guard_image_tables",
    );
    assert_every_pointer_is_guarded(&spirv);
    let all = instructions(&spirv);
    let lengths = all
        .iter()
        .filter(|i| i.class.opcode == Op::ArrayLength)
        .count();
    assert!(
        lengths >= 3,
        "{lengths} array length reads: the two lookups and the slots should each be bounded"
    );
}
