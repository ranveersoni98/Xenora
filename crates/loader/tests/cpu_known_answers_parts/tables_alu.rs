const ADD_SUB_FLAGS: &str = r"
@ add al, bl
  00d8
  SDM 2A ADD; 1 3.4.3.1
add8_signed_overflow: rax=1122334455667f7f rbx=1 => rax=1122334455667f80 f=cpAzSO
add8_wrap_to_zero: rax=11223344556600ff rbx=1 => rax=1122334455660000 f=CPAZso
add8_neg_neg_overflow: rax=80 rbx=80 => rax=0 f=CPaZsO
add8_half_carry_only: rax=0f rbx=1 => rax=10 f=cpAzso
add8_even_parity: rax=1 rbx=2 => rax=3 f=cPazso
add8_both_max_positive: rax=7f rbx=7f => rax=fe f=cpAzSO
add8_carry_and_overflow_to_positive: rax=80 rbx=ff => rax=7f f=CpazsO
@ add ax, bx
  6601d8
  SDM 2A ADD; 1 3.4.1.1
add16_signed_overflow_preserves_upper48: rax=1122334455667fff rbx=1 => rax=1122334455668000 f=cPAzSO
add16_carry_does_not_enter_bit16: rax=112233445566ffff rbx=1 => rax=1122334455660000 f=CPAZso
@ add ax, bx
  6601d8
  SDM 2A ADD; 1 3.4.3.1
add16_parity_is_low_byte_only: rax=100 rbx=0 => rax=100 f=cPazso
@ add eax, ebx
  01d8
  SDM 2A ADD; 1 3.4.1.1
add32_signed_overflow_zero_extends: rax=ffffffff7fffffff rbx=ffffffff00000001 => rax=80000000 f=cPAzSO
@ add eax, ebx
  01d8
  SDM 2A ADD; 1 3.4.3.1
add32_two_minimums: rax=ffffffff80000000 rbx=80000000 => rax=0 f=CPaZsO
@ add rax, rbx
  4801d8
  SDM 2A ADD; 1 3.4.3.1
add64_signed_overflow: rax=7fffffffffffffff rbx=1 => rax=8000000000000000 f=cPAzSO
add64_unsigned_wrap: rax=ffffffffffffffff rbx=1 => rax=0 f=CPAZso
@ add rax, -1
  4883c0ff
  SDM 2A ADD; 2A 2.2.1.5
add64_imm8_is_sign_extended: rax=0 => rax=ffffffffffffffff f=cPazSo
@ add rax, 0xffffffff80000000
  480500000080
  SDM 2A ADD; 2A 2.2.1.5
add64_imm32_is_sign_extended: rax=80000000 => rax=0 f=CPaZso
@ add byte ptr [rdi+1], 0x80
  80470180
  SDM 2A ADD
add8_memory_destination: rdi=D m0=017f02 => m0=01ff02 f=cPazSo
@ add rax, rax
  4801c0
  SDM 2A ADD
add64_register_aliased_doubles: rax=8000000000000001 => rax=2 f=CpazsO
@ sub al, bl
  28d8
  SDM 2B SUB; 1 3.4.3.1
sub8_borrow_from_zero: rax=0 rbx=1 => rax=ff f=CPAzSo
sub8_min_minus_one: rax=80 rbx=1 => rax=7f f=cpAzsO
sub8_positive_minus_negative: rax=7f rbx=ff => rax=80 f=CpazSO
sub8_zero_minus_min: rax=0 rbx=80 => rax=80 f=CpazSO
sub8_half_borrow_only: rax=10 rbx=1 => rax=0f f=cPAzso
@ sub ax, bx
  6629d8
  SDM 2B SUB; 1 3.4.1.1
sub16_borrow_preserves_upper48: rax=1122334455660000 rbx=1 => rax=112233445566ffff f=CPAzSo
@ sub eax, ebx
  29d8
  SDM 2B SUB; 1 3.4.1.1
sub32_borrow_zero_extends: rax=ffffffff00000000 rbx=1 => rax=ffffffff f=CPAzSo
@ sub rax, rbx
  4829d8
  SDM 2B SUB; 1 3.4.3.1
sub64_min_minus_one: rax=8000000000000000 rbx=1 => rax=7fffffffffffffff f=cPAzsO
sub64_zero_minus_min: rax=0 rbx=8000000000000000 => rax=8000000000000000 f=CPazSO
@ sub rax, rax
  4829c0
  SDM 2B SUB
sub64_self_is_zero: rax=deadbeefcafef00d => rax=0 f=cPaZso
@ cmp eax, ebx
  39d8
  SDM 2A CMP
cmp32_writes_no_register: rax=ffffffff00000005 rbx=ffffffff00000005 => f=cPaZso
@ cmp ax, -1
  6683f8ff
  SDM 2A CMP
cmp16_imm8_sign_extended: rax=ffff => f=cPaZso
";

const CARRY_CHAINS: &str = r"
@ adc al, bl
  10d8
  SDM 2A ADC; 1 3.4.3.1
adc8_all_ones_plus_carry: rax=ff rbx=ff f=C => rax=ff f=CPAzSo
adc8_carry_alone_overflows: rax=7f rbx=0 f=C => rax=80 f=cpAzSO
@ adc al, 0xff
  14ff
  SDM 2A ADC; 1 3.4.3.1
adc8_source_plus_carry_wraps: rax=0 f=C => rax=0 f=CPAZso
@ adc al, bl
  10d8
  SDM 2A ADC
adc8_without_carry: rax=ff rbx=0 f= => rax=ff f=cPazSo
@ adc ax, bx
  6611d8
  SDM 2A ADC; 1 3.4.1.1
adc16_carry_wraps: rax=112233445566ffff rbx=0 f=C => rax=1122334455660000 f=CPAZso
@ adc eax, ebx
  11d8
  SDM 2A ADC; 1 3.4.1.1
adc32_carry_wraps_zero_extends: rax=ffffffffffffffff rbx=0 f=C => rax=0 f=CPAZso
@ adc rax, rbx
  4811d8
  SDM 2A ADC; 1 3.4.3.1
adc64_max_plus_max_plus_carry: rax=7fffffffffffffff rbx=7fffffffffffffff f=C => rax=ffffffffffffffff f=cPAzSO
@ adc qword ptr [rdi], 0
  48831700
  SDM 2A ADC
adc64_memory_destination: rdi=D m0=ffffffffffffffff f=C => m0=0000000000000000 f=CPAZso
@ sbb al, bl
  18d8
  SDM 2B SBB; 1 3.4.3.1
sbb8_zero_minus_ff_minus_borrow: rax=0 rbx=ff f=C => rax=0 f=CPAZso
sbb8_borrow_alone: rax=0 rbx=0 f=C => rax=ff f=CPAzSo
sbb8_borrow_alone_overflows: rax=80 rbx=7f f=C => rax=0 f=cPAZsO
@ sbb eax, eax
  19c0
  SDM 2B SBB; 1 3.4.1.1
sbb32_self_broadcasts_borrow: rax=ffffffff00001234 f=C => rax=ffffffff f=CPAzSo
@ sbb eax, eax
  19c0
  SDM 2B SBB
sbb32_self_without_borrow: rax=ffffffff00001234 f= => rax=0 f=cPaZso
@ sbb rax, 0
  4883d800
  SDM 2B SBB; 1 3.4.3.1
sbb64_min_minus_zero_minus_borrow: rax=8000000000000000 f=C => rax=7fffffffffffffff f=cPAzsO
@ add rax, rcx; adc rdx, rbx
  4801c8 4811da
  SDM 2A ADC
add128_carry_into_high_half: rax=ffffffffffffffff rdx=7fffffffffffffff rcx=1 rbx=0 => rax=0 rdx=8000000000000000 f=cPAzSO
@ sub rax, rcx; sbb rdx, rbx
  4829c8 4819da
  SDM 2B SBB
sub128_borrow_from_high_half: rax=0 rdx=8000000000000000 rcx=1 rbx=0 => rax=ffffffffffffffff rdx=7fffffffffffffff f=cPAzsO
@ clc; 1: mov rax, [rsi]; adc [rdi], rax; lea rsi, [rsi+8]; lea rdi, [rdi+8]; dec ecx; jnz 1b
  f8 488b06 481107 488d7608 488d7f08 ffc9 75ee
  SDM 2A ADC; 2A DEC; 2A LEA
add256_loop_dec_preserves_carry: rsi=D+20 rdi=D rcx=4 m0=ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff m20=0100000000000000000000000000000000000000000000000000000000000000 => rsi=D+40 rdi=D+20 rax=0 rcx=0 f=CPaZso m0=0000000000000000000000000000000000000000000000000000000000000000
@ sub rax, r8; sbb rbx, r9; sbb rcx, r10
  4c29c0 4c19cb 4c19d1
  SDM 2B SBB
sub192_mixed_borrow_chain: rax=0 rbx=0 rcx=0 r8=1 r9=0 r10=0 => rax=ffffffffffffffff rbx=ffffffffffffffff rcx=ffffffffffffffff f=CPAzSo
@ inc al
  fec0
  SDM 2A INC
inc8_overflow_keeps_carry_set: rax=7f f=C => rax=80 f=CpAzSO
inc8_wrap_keeps_carry_clear: rax=ff f= => rax=0 f=cPAZso
@ inc eax
  ffc0
  SDM 2A INC; 1 3.4.1.1
inc32_wrap_zero_extends: rax=ffffffffffffffff f=C => rax=0 f=CPAZso
@ dec al
  fec8
  SDM 2A DEC
dec8_overflow_keeps_carry_clear: rax=80 f= => rax=7f f=cpAzsO
@ dec rax
  48ffc8
  SDM 2A DEC
dec64_borrow_keeps_carry_set: rax=0 f=C => rax=ffffffffffffffff f=CPAzSo
@ dec word ptr [rdi]
  66ff0f
  SDM 2A DEC
dec16_memory: rdi=D m0=000000 f= => m0=ffff00 f=cPAzSo
@ neg al
  f6d8
  SDM 2B NEG
neg8_zero: rax=0 => rax=0 f=cPaZso
neg8_min_overflows: rax=80 => rax=80 f=CpazSO
neg8_one: rax=1 => rax=ff f=CPAzSo
@ neg rax
  48f7d8
  SDM 2B NEG
neg64_min: rax=8000000000000000 => rax=8000000000000000 f=CPazSO
@ neg eax
  f7d8
  SDM 2B NEG; 1 3.4.1.1
neg32_zero_extends: rax=ffffffff00000001 => rax=ffffffff f=CPAzSo
@ not eax
  f7d0
  SDM 2B NOT; 1 3.4.1.1
not32_zero_extends_no_flags: rax=ffffffff0000ffff => rax=ffff0000 f=*
@ not ah
  f6d4
  SDM 2B NOT
not8_high_byte: rax=1122334455660f77 => rax=112233445566f077 f=*
@ 1: mov rax, [rsi]; adc [rdi], rax; lea rsi, [rsi+8]; lea rdi, [rdi+8]; dec ecx; jnz 1b
  488b06 481107 488d7608 488d7f08 ffc9 75ee
  SDM 2A ADC; 2A DEC; 2A LEA
add256_loop_without_clc: rsi=D+20 rdi=D rcx=4 f=C m0=ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff m20=0000000000000000000000000000000000000000000000000000000000000000 => rsi=D+40 rdi=D+20 rax=0 rcx=0 f=CPaZso m0=0000000000000000000000000000000000000000000000000000000000000000
";

const LOGIC: &str = r"
@ and rax, -16
  4883e0f0
  SDM 2A AND; 2A 2.2.1.5
and64_imm8_sign_extended: rax=ffffffffffffffff => rax=fffffffffffffff0 f=cPzSo
@ and eax, 0x80000000
  2500000080
  SDM 2A AND; 1 3.4.1.1
and32_imm32_zero_extends: rax=ffffffffffffffff => rax=80000000 f=cPzSo
@ and ax, bx
  6621d8
  SDM 2A AND; 1 3.4.1.1
and16_preserves_upper48: rax=1122334455668001 rbx=7ffe => rax=1122334455660000 f=cPZso
@ or al, bl
  08d8
  SDM 2B OR
or8_sign: rax=1122334455667700 rbx=81 => rax=1122334455667781 f=cPzSo
@ or rax, 0xffffffff80000000
  480d00000080
  SDM 2B OR; 2A 2.2.1.5
or64_imm32_sign_extended: rax=1 => rax=ffffffff80000001 f=cpzSo
@ xor eax, eax
  31c0
  SDM 2B XOR; 1 3.4.1.1
xor32_self_zeroes_all_64: rax=ffffffffffffffff => rax=0 f=cPZso
@ xor al, bl
  30d8
  SDM 2B XOR
xor8_parity_odd: rax=ff rbx=80 => rax=7f f=cpzso
@ test al, bl
  84d8
  SDM 2B TEST
test8_sign_no_write: rax=ff rbx=80 => f=cpzSo
@ test rax, 0xffffffff80000000
  48a900000080
  SDM 2B TEST
test64_imm32_sign_extended: rax=4000000000000000 => f=cPzso
@ test eax, 0xffffffff
  a9ffffffff
  SDM 2B TEST
test32_imm_ignores_upper32: rax=ffffffff00000000 => f=cPZso
";

const PARTIAL_REGISTERS: &str = r"
@ mov ah, 0x12
  b412
  SDM 1 3.4.1.1 Table 3-2
mov_ah_leaves_the_rest: rax=8877665544332211 => rax=8877665544331211 f=*
@ mov spl, 0x12
  40b412
  SDM 1 3.4.1.1 Table 3-2; 2A 2.2.1.2
mov_spl_needs_rex_and_is_not_ah: rsp=S => rsp=S+12 f=*
@ mov sil, 0x5a
  40b65a
  SDM 1 3.4.1.1 Table 3-2
mov_sil_is_low_byte_of_rsi: rsi=8877665544332211 => rsi=887766554433225a f=*
@ mov dh, 0x5a
  b65a
  SDM 1 3.4.1.1 Table 3-2
mov_dh_without_rex_is_not_sil: rdx=8877665544332211 rsi=0102030405060708 => rdx=8877665544335a11 f=*
@ mov bpl, dil
  4088fd
  SDM 1 3.4.1.1 Table 3-2
mov_bpl_is_low_byte_of_rbp: rbp=8877665544332211 rdi=aabbccddeeff0099 => rbp=8877665544332299 f=*
@ mov ch, bh
  88fd
  SDM 1 3.4.1.1 Table 3-2
mov_ch_without_rex_is_not_bpl: rcx=8877665544332211 rbx=aabbccddeeff0099 => rcx=8877665544330011 f=*
@ mov r8b, r15b
  4588f8
  SDM 1 3.4.1.1
mov_r8b_preserves_upper56: r8=8877665544332211 r15=aabbccddeeff0099 => r8=8877665544332299 f=*
@ mov r8w, r15w
  664589f8
  SDM 1 3.4.1.1
mov_r8w_preserves_upper48: r8=8877665544332211 r15=aabbccddeeff0099 => r8=8877665544330099 f=*
@ mov r8d, r15d
  4589f8
  SDM 1 3.4.1.1
mov_r8d_clears_upper32: r8=8877665544332211 r15=aabbccddeeff0099 => r8=eeff0099 f=*
@ mov eax, eax
  89c0
  SDM 1 3.4.1.1
mov_eax_eax_clears_upper32: rax=8877665544332211 => rax=44332211 f=*
@ mov rax, 0xffffffff80000000
  48c7c000000080
  SDM 2B MOV; 2A 2.2.1.5
mov_rax_imm32_sign_extends: rax=0 => rax=ffffffff80000000 f=*
@ mov eax, 0x80000000
  b800000080
  SDM 2B MOV; 1 3.4.1.1
mov_eax_imm32_zero_extends: rax=ffffffffffffffff => rax=80000000 f=*
@ movabs rax, 0x8000000000000001
  48b80100000000000080
  SDM 2B MOV; 2A 2.2.1.5
movabs_imm64: rax=0 => rax=8000000000000001 f=*
@ xchg ah, al
  86e0
  SDM 2B XCHG; 1 3.4.1.1 Table 3-2
xchg_ah_al: rax=8877665544332211 => rax=8877665544331122 f=*
@ xchg eax, ebx
  93
  SDM 2B XCHG; 1 3.4.1.1
xchg_eax_ebx_clears_both_uppers: rax=1111111122222222 rbx=3333333344444444 => rax=44444444 rbx=22222222 f=*
@ xchg r9w, ax
  664191
  SDM 2B XCHG; 1 3.4.1.1
xchg_ax_r9w_preserves_both_uppers: rax=1111111122222222 r9=3333333344445555 => rax=1111111122225555 r9=3333333344442222 f=*
@ xchg rax, r8
  4990
  SDM 2B XCHG; 2A 2.2.1
xchg_rax_r8_is_not_nop: rax=1 r8=2 => rax=2 r8=1 f=*
@ nop
  90
  SDM 2B NOP
nop_leaves_rax_upper_intact: rax=8877665544332211 => f=*
@ xchg [rdi], rax
  488707
  SDM 2B XCHG
xchg_memory: rdi=D rax=0102030405060708 m0=1122334455667788 => rax=8877665544332211 m0=0807060504030201 f=*
@ add bh, cl
  00cf
  SDM 2A ADD; 1 3.4.1.1
add_bh_carry_stays_in_byte: rbx=887766554433ff11 rcx=1 => rbx=8877665544330011 f=CPAZso
@ add ah, al
  00c4
  SDM 2A ADD; 1 3.4.1.1
add_ah_al_same_register: rax=887766554433807f => rax=887766554433ff7f f=cPazSo
@ movzx eax, bh
  0fb6c7
  SDM 2B MOVZX
movzx_eax_bh: rax=ffffffffffffffff rbx=112233445566f788 => rax=f7 f=*
@ movzx ax, bl
  660fb6c3
  SDM 2B MOVZX; 1 3.4.1.1
movzx_ax_bl_preserves_upper48: rax=8877665544332211 rbx=ff => rax=88776655443300ff f=*
@ movsx ax, bl
  660fbec3
  SDM 2B MOVSX; 1 3.4.1.1
movsx_ax_bl_preserves_upper48: rax=8877665544332211 rbx=80 => rax=887766554433ff80 f=*
@ movsx eax, bl
  0fbec3
  SDM 2B MOVSX; 1 3.4.1.1
movsx_eax_bl_zero_extends_upper32: rax=8877665544332211 rbx=80 => rax=ffffff80 f=*
@ movsx rax, bx
  480fbfc3
  SDM 2B MOVSX
movsx_rax_bx: rax=0 rbx=8000 => rax=ffffffffffff8000 f=*
@ movsxd rax, ebx
  4863c3
  SDM 2B MOVSXD
movsxd_rax_ebx: rax=0 rbx=1111111180000000 => rax=ffffffff80000000 f=*
@ movzx r10d, word ptr [rsi]
  440fb716
  SDM 2B MOVZX
movzx_r10d_word_memory: rsi=D m0=feff r10=ffffffffffffffff => r10=fffe f=*
@ cbw
  6698
  SDM 2A CBW
cbw: rax=1122334455667780 => rax=112233445566ff80 f=*
@ cwde
  98
  SDM 2A CBW; 1 3.4.1.1
cwde: rax=1122334455668000 => rax=ffff8000 f=*
@ cdqe
  4898
  SDM 2A CBW
cdqe: rax=1122334480000000 => rax=ffffffff80000000 f=*
@ cwd
  6699
  SDM 2A CWD; 1 3.4.1.1
cwd_preserves_rdx_upper48: rax=8000 rdx=1122334455667788 => rdx=112233445566ffff f=*
@ cdq
  99
  SDM 2A CWD; 1 3.4.1.1
cdq_zero_extends_rdx: rax=ffffffff80000000 rdx=1122334455667788 => rdx=ffffffff f=*
@ cqo
  4899
  SDM 2A CWD
cqo_positive: rax=7fffffffffffffff rdx=1122334455667788 => rdx=0 f=*
@ bswap eax
  0fc8
  SDM 2A BSWAP; 1 3.4.1.1
bswap32_zero_extends: rax=ffffffff01020304 => rax=4030201 f=*
@ bswap r15
  490fcf
  SDM 2A BSWAP
bswap64_r15: r15=0102030405060708 => r15=0807060504030201 f=*
@ setc ah
  0f92c4
  SDM 2B SETcc; 1 3.4.1.1
setc_ah_only_changes_ah: rax=8877665544332211 f=C => rax=8877665544330111 f=*
@ cmovz eax, ebx
  0f44c3
  SDM 2A CMOVcc; 1 3.4.1.1
cmov32_false_still_zero_extends: rax=ffffffff11112222 rbx=3 f= => rax=11112222 f=*
@ cmovz ax, bx
  660f44c3
  SDM 2A CMOVcc; 1 3.4.1.1
cmov16_false_changes_nothing: rax=ffffffff11112222 rbx=3 f= => f=*
@ cmovz rax, rbx
  480f44c3
  SDM 2A CMOVcc
cmov64_true: rax=1 rbx=8000000000000000 f=Z => rax=8000000000000000 f=*
@ lea eax, [rbx+rcx]
  8d040b
  SDM 2A LEA; 1 3.4.1.1
lea32_truncates_and_zero_extends: rax=ffffffffffffffff rbx=ffffffff rcx=1 => rax=0 f=*
@ lea ax, [rbx+rcx]
  668d040b
  SDM 2A LEA; 1 3.4.1.1
lea16_preserves_upper48: rax=1122334455667788 rbx=12345 rcx=1 => rax=1122334455662346 f=*
@ lea rax, [ebx+ecx*8+4]
  67488d44cb04
  SDM 2A LEA (Table 3-56 rows 64/32)
lea64_addr32_truncates_effective_address: rax=0 rbx=ffffffffffffffff rcx=1 => rax=0b f=*
@ lea rax, [rbx+rcx*8-128]
  488d44cb80
  SDM 2A LEA; 2A 2.1.5
lea64_negative_scaled: rbx=100 rcx=ffffffffffffffff => rax=78 f=*
@ lea rax, [rbx+r12*4]
  4a8d04a3
  SDM 2A 2.2.1.2
lea_r12_index_allowed: rbx=10 r12=3 => rax=1c f=*
@ lea rax, [r13]
  498d4500
  SDM 2A 2.2.1.2
lea_r13_base_disp0: r13=1234567812345678 => rax=1234567812345678 f=*
@ lea rax, [rip+0x10]
  488d0510000000
  SDM 2A 2.2.1.6
lea_rip_relative: rax=0 => rax=C+17 f=*
@ mov rax, [rip+0xffff9]
  488b05f9ff0f00
  SDM 2A 2.2.1.6
load_rip_relative: m0=0102030405060708 => rax=0807060504030201 f=*
@ mov dword ptr [rip+0xffff6], 0x11223344
  c705f6ff0f0044332211
  SDM 2A 2.2.1.6
store_rip_relative_with_imm32: m0=00 => m0=44332211 f=*
";

const EXCHANGE: &str = r"
@ xadd eax, ebx
  0fc1d8
  SDM 2B XADD; 1 3.4.1.1
xadd32_reg_reg: rax=ffffffff00000001 rbx=ffffffff00000002 => rax=3 rbx=1 f=cPazso
@ xadd al, ah
  0fc0e0
  SDM 2B XADD
xadd8_al_ah: rax=1122334455660180 => rax=1122334455668081 f=cPazSo
@ xadd rax, rax
  480fc1c0
  SDM 2B XADD
xadd64_same_register_doubles: rax=5 => rax=0a f=cPazso
@ lock xadd [rdi], rbx
  f0480fc11f
  SDM 2B XADD
xadd64_memory: rdi=D rbx=1 m0=ffffffffffffffff => rbx=ffffffffffffffff m0=0000000000000000 f=CPAZso
@ cmpxchg ebx, ecx
  0fb1cb
  SDM 2A CMPXCHG; 1 3.4.1.1
cmpxchg32_equal: rax=ffffffff00000005 rbx=ffffffff00000005 rcx=ffffffff00000009 => rbx=9 f=cPaZso
@ cmpxchg bl, cl
  0fb0cb
  SDM 2A CMPXCHG
cmpxchg8_not_equal_loads_al: rax=1122334455667710 rbx=aabbccddeeff0001 rcx=99 => rax=1122334455667701 f=cPAzso
@ lock cmpxchg [rdi], rcx
  f0480fb10f
  SDM 2A CMPXCHG
cmpxchg64_memory_not_equal: rdi=D rax=1 rcx=7 m0=0200000000000000 => rax=2 f=CPAzSo
@ lock cmpxchg8b [rdi]
  f00fc70f
  SDM 2A CMPXCHG8B; 1 3.4.1.1
cmpxchg8b_equal: rdi=D rdx=ffffffff11111111 rax=ffffffff22222222 rcx=33333333 rbx=44444444 m0=2222222211111111 f=CPASO => m0=4444444433333333 f=CPAZSO
cmpxchg8b_not_equal: rdi=D rdx=ffffffff11111111 rax=ffffffff22222222 rcx=33333333 rbx=44444444 m0=2322222211111111 f=Z => rax=22222223 rdx=11111111 f=cpazso
@ lock cmpxchg16b [rdi]
  f0480fc70f
  SDM 2A CMPXCHG16B
cmpxchg16b_equal: rdi=D rdx=2 rax=1 rcx=4 rbx=3 m0=01000000000000000200000000000000 f= => m0=03000000000000000400000000000000 f=cpaZso
cmpxchg16b_not_equal: rdi=D rdx=2 rax=1 rcx=4 rbx=3 m0=01000000000000000300000000000000 f=ZC => rdx=3 f=Cpazso
@ xadd [rdi], rbx
  480fc11f
  SDM 2B XADD
xadd64_memory_without_lock: rdi=D rbx=1 m0=ffffffffffffffff => rbx=ffffffffffffffff m0=0000000000000000 f=CPAZso
@ cmpxchg [rdi], rcx
  480fb10f
  SDM 2A CMPXCHG
cmpxchg64_memory_not_equal_without_lock: rdi=D rax=1 rcx=7 m0=0200000000000000 => rax=2 f=CPAzSo
cmpxchg64_memory_equal_without_lock: rdi=D rax=2 rcx=7 m0=0200000000000000 => m0=0700000000000000 f=cPaZso
@ cmpxchg8b [rdi]
  0fc70f
  SDM 2A CMPXCHG8B; 1 3.4.1.1
cmpxchg8b_equal_without_lock: rdi=D rdx=ffffffff11111111 rax=ffffffff22222222 rcx=33333333 rbx=44444444 m0=2222222211111111 f=CPASO => m0=4444444433333333 f=CPAZSO
@ cmpxchg16b [rdi]
  480fc70f
  SDM 2A CMPXCHG16B
cmpxchg16b_equal_without_lock: rdi=D rdx=2 rax=1 rcx=4 rbx=3 m0=01000000000000000200000000000000 f= => m0=03000000000000000400000000000000 f=cpaZso
@ cmpxchg16b [rdi+8]
  !480fc74f08
  SDM 2A CMPXCHG16B
cmpxchg16b_unaligned_without_lock_is_gp: rdi=D => ! GP
@ .byte 0x87,0xd8
  87d8
  SDM 2B XCHG (87 /r); 1 3.4.1.1
xchg_modrm_eax_ebx_clears_both_uppers: rax=1111111122222222 rbx=3333333344444444 => rax=44444444 rbx=22222222 f=*
@ .byte 0x66,0x44,0x87,0xc8
  664487c8
  SDM 2B XCHG (87 /r); 1 3.4.1.1
xchg_modrm_ax_r9w_preserves_both_uppers: rax=1111111122222222 r9=3333333344445555 => rax=1111111122225555 r9=3333333344442222 f=*
";

const FLAG_MOVES: &str = r"
@ lahf
  9f
  SDM 2A LAHF
lahf: rax=8877665544332211 f=CPASO => rax=8877665544339711 f=*
lahf_zero: rax=8877665544332211 f=Z => rax=8877665544334211 f=*
lahf_carry_only: rax=ffffffffffffffff f=C => rax=ffffffffffff03ff f=*
lahf_parity_only: rax=ffffffffffffffff f=P => rax=ffffffffffff06ff f=*
lahf_adjust_only: rax=ffffffffffffffff f=A => rax=ffffffffffff12ff f=*
lahf_sign_only: rax=ffffffffffffffff f=S => rax=ffffffffffff82ff f=*
lahf_does_not_store_of: rax=ffffffffffffffff f=O => rax=ffffffffffff02ff f=*
@ rex.w lahf
  489f
  SDM 2A LAHF; 2A 2.2.1.2
lahf_rex_w_changes_nothing: rax=ffffffffffffffff f=CO => rax=ffffffffffff03ff f=*
@ sahf; lahf
  9e 9f
  SDM 2B SAHF
sahf_ignores_bits_1_3_5: rax=ff00 f=O => rax=d700 f=CPAZSO
@ sahf
  9e
  SDM 2B SAHF
sahf_clear_keeps_of: rax=2800 f=OC => f=cpazsO
sahf_carry_only: rax=100 f=O => f=CpazsO
sahf_parity_only: rax=400 f=O => f=cPazsO
sahf_adjust_only: rax=1000 f=O => f=cpAzsO
sahf_zero_only: rax=4000 f=O => f=cpaZsO
sahf_sign_only: rax=8000 f=O => f=cpazSO
sahf_reads_only_ah: rax=ffffffffffff00ff f=CPAZS => f=cpazso
@ stc
  f9
  SDM 2B STC
stc: f=PAZSO => f=CPAZSO
@ clc
  f8
  SDM 2A CLC
clc: f=CPAZSO => f=cPAZSO
@ cmc; cmc; cmc
  f5 f5 f5
  SDM 2A CMC
cmc: f=CZ => f=cpaZso
@ pushfq; add al, al; popfq
  9c 00c0 9d
  SDM 2B PUSHF; 2B POPF
pushfq_popfq_status_round_trip: rax=40 f=CPAZS => rax=80 f=CPAZSo
@ pushfq; pop rax
  9c 58
  SDM 2B PUSHF; 2B POP
pushfq_pushes_reserved_bit_and_status: rsp=S f=CPAZSo => rax=00000000000000d7 rsp=S f=*
pushfq_pushes_of_bit: rsp=S f=O => rax=0000000000000802 rsp=S f=*
@ push rax; popfq
  50 9d
  SDM 2B PUSH; 2B POPF
popfq_restores_every_modelled_flag: rsp=S rax=00000000000008d7 f= => rsp=S f=CPAZSO
popfq_clears_every_modelled_flag: rsp=S rax=0000000000000002 f=CPAZSO => rsp=S f=cpazso
popfq_ignores_unmodelled_bits: rsp=S rax=ffffffffffff08d7 f= => rsp=S f=CPAZSO
@ .byte 0x66,0x9c
  669c
  SDM 2B PUSHF/PUSHFD/PUSHFQ
operand_size_pushfq_is_refused: rsp=S f=C => ! UD
@ .byte 0x66,0x9d
  669d
  SDM 2B POPF/POPFD/POPFQ
operand_size_popfq_is_refused: rsp=S f=C => ! UD
";

const SHIFT_ROTATE: &str = r"
@ shl al, 1
  d0e0
  SDM 2B SAL/SHL
shl8_by1_overflow: rax=1122334455667781 => rax=1122334455667702 f=CpzsO
shl8_by1_sign_change: rax=40 => rax=80 f=cpzSO
shl8_by1_no_overflow: rax=c0 => rax=80 f=CpzSo
@ shl al, 7
  c0e007
  SDM 2B SAL/SHL
shl8_by7_last_bit_out: rax=3 => rax=80 f=CpzS
@ shl al, 8
  c0e008
  SDM 2B SAL/SHL
shl8_by8_result_zero_cf_undefined: rax=11223344556677ff => rax=1122334455667700 f=PZs
@ shl ax, 16
  66c1e010
  SDM 2B SAL/SHL
shl16_by16_result_zero_cf_undefined: rax=112233445566ffff => rax=1122334455660000 f=PZs
@ shl eax, cl
  d3e0
  SDM 2B SAL/SHL; 1 3.4.1.1
shl32_cl32_is_count_zero: rax=ffffffff80000001 rcx=20 => rax=80000001 f=*
@ shl eax, cl
  d3e0
  SDM 2B SAL/SHL
shl32_cl33_is_count_one: rax=80000001 rcx=21 => rax=2 f=CpzsO
@ shl eax, 31
  c1e01f
  SDM 2B SAL/SHL
shl32_by31: rax=3 => rax=80000000 f=CPzS
@ shl rax, 63
  48c1e03f
  SDM 2B SAL/SHL
shl64_by63: rax=1 => rax=8000000000000000 f=cPzS
@ shl rax, cl
  48d3e0
  SDM 2B SAL/SHL
shl64_cl64_is_count_zero: rax=8000000000000001 rcx=40 => f=*
shl64_cl65_is_count_one: rax=8000000000000001 rcx=ff41 => rax=2 f=CpzsO
@ shl al, cl
  d2e0
  SDM 2B SAL/SHL
shl8_cl_ff_masks_to_31: rax=ff rcx=ff => rax=0 f=PZs
@ shr al, 1
  d0e8
  SDM 2B SHR
shr8_by1_of_is_old_msb: rax=81 => rax=40 f=CpzsO
shr8_by1_positive: rax=7e => rax=3f f=cPzso
@ shr ax, 15
  66c1e80f
  SDM 2B SHR
shr16_by15: rax=112233445566c000 => rax=1122334455660001 f=Cpzs
@ shr eax, 31
  c1e81f
  SDM 2B SHR; 1 3.4.1.1
shr32_by31_zero_extends: rax=ffffffff80000000 => rax=1 f=cpzs
@ shr rax, 63
  48c1e83f
  SDM 2B SHR
shr64_by63_last_bit_out: rax=c000000000000000 => rax=1 f=Cpzs
@ sar al, 1
  d0f8
  SDM 2B SAR
sar8_by1_clears_of: rax=81 => rax=c0 f=CPzSo
@ sar al, 7
  c0f807
  SDM 2B SAR
sar8_by7: rax=80 => rax=ff f=cPzS
@ sar al, 8
  c0f808
  SDM 2B SAR
sar8_by8_cf_is_sign: rax=80 => rax=ff f=CPzS
@ sar al, 31
  c0f81f
  SDM 2B SAR
sar8_by31_positive: rax=7f => rax=0 f=cPZs
@ sar ax, 20
  66c1f814
  SDM 2B SAR
sar16_by20_negative: rax=1122334455668000 => rax=112233445566ffff f=CPzS
@ sar eax, 31
  c1f81f
  SDM 2B SAR; 1 3.4.1.1
sar32_by31_zero_extends: rax=ffffffff80000000 => rax=ffffffff f=cPzS
@ sar rax, 2
  48c1f802
  SDM 2B SAR (-9 by 2 bits example)
sar64_rounds_to_minus_infinity: rax=fffffffffffffff7 => rax=fffffffffffffffd f=CpzS
@ shl qword ptr [rdi], 1
  48d127
  SDM 2B SAL/SHL
shl64_memory_by1: rdi=D m0=0000000000000080 => m0=0000000000000000 f=CPZsO
@ rol al, 1
  d0c0
  SDM 2B ROL
rol8_by1: rax=80 => rax=1 f=CO keep=PAZS
@ rol al, 8
  c0c008
  SDM 2B ROL
rol8_by8_identity_updates_cf: rax=81 f= => rax=81 f=Cpazs
@ rol al, 9
  c0c009
  SDM 2B ROL
rol8_by9_is_rotate_by_one_with_of_undefined: rax=81 f= => rax=3 f=Cpazs
@ rol ax, 16
  66c1c010
  SDM 2B ROL
rol16_by16_identity_updates_cf: rax=1122334455668000 f=C => f=cpazs
@ rol eax, cl
  d3c0
  SDM 2B ROL; 1 3.4.1.1
rol32_cl32_affects_no_flags: rax=ffffffff80000001 rcx=20 => rax=80000001 f=*
@ rol rax, 63
  48c1c03f
  SDM 2B ROL
rol64_by63: rax=1 f= => rax=8000000000000000 f=cpazs
@ ror al, 1
  d0c8
  SDM 2B ROR
ror8_by1: rax=1 => rax=80 f=CO keep=PAZS
ror8_by1_two_top_bits_equal: rax=81 => rax=c0 f=Co keep=PAZS
@ ror al, 8
  c0c808
  SDM 2B ROR
ror8_by8_identity_updates_cf: rax=7f f=C => f=cpazs
@ ror rax, cl
  48d3c8
  SDM 2B ROR
ror64_cl64_affects_no_flags: rax=1 rcx=40 => f=*
ror64_cl65_is_one: rax=1 rcx=41 => rax=8000000000000000 f=CO keep=PAZS
@ rcl al, 1
  d0d0
  SDM 2B RCL
rcl8_by1_clear_carry_in: rax=80 f= => rax=0 f=CpazsO
rcl8_by1_set_carry_in_preserves_szap: rax=80 f=CPAZS => rax=1 f=CPAZSO
@ rcl al, 8
  c0d008
  SDM 2B RCL
rcl8_by8: rax=1 f= => rax=0 f=Cpazs
@ rcl al, 9
  c0d009
  SDM 2B RCL
rcl8_by9_is_identity: rax=a5 f=C => f=Cpazs
@ rcl ax, 17
  66c1d011
  SDM 2B RCL
rcl16_by17_is_identity: rax=112233445566a5a5 f= => f=cpazs
@ rcl ax, 16
  66c1d010
  SDM 2B RCL
rcl16_by16: rax=1122334455660001 f=C => rax=1122334455668000 f=Cpazs
@ rcl eax, 31
  c1d01f
  SDM 2B RCL
rcl32_by31: rax=ffffffff00000003 f=C => rax=c0000000 f=Cpazs
@ rcl rax, 63
  48c1d03f
  SDM 2B RCL
rcl64_by63: rax=3 f= => rax=8000000000000000 f=Cpazs
@ rcl eax, cl
  d3d0
  SDM 2B RCL; 1 3.4.1.1
rcl32_cl32_affects_nothing_but_extension: rax=ffffffff80000001 rcx=20 => rax=80000001 f=*
@ rcr al, 1
  d0d8
  SDM 2B RCR
rcr8_by1_clear_carry_in: rax=1 f= => rax=0 f=Cpazso
rcr8_by1_set_carry_in: rax=1 f=C => rax=80 f=CpazsO
@ rcr al, 10
  c0d80a
  SDM 2B RCR
rcr8_by10_is_by_one_mod_9: rax=2 f=C => rax=81 f=cpazs
@ rcr rax, 1
  48d1d8
  SDM 2B RCR
rcr64_by1: rax=8000000000000001 f= => rax=4000000000000000 f=CpazsO
@ shr rdx, 1; rcr rax, 1
  48d1ea 48d1d8
  SDM 2B SHR; 2B RCR
shr_rcr_128bit_right_shift: rdx=3 rax=0 => rdx=1 rax=8000000000000000
@ shld eax, ebx, 4
  0fa4d804
  SDM 2B SHLD; 1 3.4.1.1
shld32_by4: rax=ffffffff12345678 rbx=9abcdef0 => rax=23456789 f=Cpzs
@ shld eax, ebx, 1
  0fa4d801
  SDM 2B SHLD
shld32_by1_sign_change: rax=40000000 rbx=80000000 => rax=80000001 f=cpzSO
@ shld eax, ebx, cl
  0fa5d8
  SDM 2B SHLD
shld32_cl32_is_count_zero: rax=12345678 rbx=ffffffff rcx=20 => f=*
@ shld rax, rbx, 63
  480fa4d83f
  SDM 2B SHLD
shld64_by63: rax=1 rbx=fffffffffffffffe => rax=ffffffffffffffff f=cPzS
@ shld ax, bx, 16
  660fa4d810
  SDM 2B SHLD (count equal to size)
shld16_by16_takes_source: rax=1122334455660001 rbx=8002 => rax=1122334455668002 f=CpzS
@ shrd eax, ebx, 8
  0facd808
  SDM 2B SHRD
shrd32_by8: rax=123456f0 rbx=9abcde77 => rax=77123456 f=CPzs
@ shrd rax, rbx, 1
  480facd801
  SDM 2B SHRD
shrd64_by1_sign_change: rax=0 rbx=1 => rax=8000000000000000 f=cPzSO
@ shrd rax, rbx, cl
  480fadd8
  SDM 2B SHRD
shrd64_cl64_is_count_zero: rax=5 rbx=1 rcx=40 => f=*
";

