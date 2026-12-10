const MULTIPLY_DIVIDE: &str = r"
@ mul bl
  f6e3
  SDM 2B MUL
mul8_max: rax=11223344556600ff rbx=ff => rax=112233445566fe01 f=CO
mul8_fits_clears_co: rax=112233445566ff0f rbx=11 => rax=11223344556600ff f=co
@ mul bx
  66f7e3
  SDM 2B MUL; 1 3.4.1.1
mul16_preserves_uppers: rax=112233445566ffff rdx=8877665544332211 rbx=ffff => rax=1122334455660001 rdx=887766554433fffe f=CO
@ mul ebx
  f7e3
  SDM 2B MUL; 1 3.4.1.1
mul32_zero_extends_both: rax=ffffffffffffffff rdx=ffffffffffffffff rbx=ffffffff => rax=1 rdx=fffffffe f=CO
@ mul rbx
  48f7e3
  SDM 2B MUL
mul64_max: rax=ffffffffffffffff rbx=ffffffffffffffff => rax=1 rdx=fffffffffffffffe f=CO
@ mul qword ptr [rsi]
  48f726
  SDM 2B MUL
mul64_memory_high_zero: rsi=D rax=4000000000000000 m0=0300000000000000 => rax=c000000000000000 rdx=0 f=co
@ imul bl
  f6eb
  SDM 2A IMUL
imul8_min_squared: rax=80 rbx=80 => rax=4000 f=CO
imul8_minus_one_squared: rax=aaff rbx=ff => rax=1 f=co
imul8_minus128: rax=80 rbx=1 => rax=ff80 f=co
@ imul rbx
  48f7eb
  SDM 2A IMUL
imul64_one_operand_negative: rax=ffffffffffffffff rbx=1 => rax=ffffffffffffffff rdx=ffffffffffffffff f=co
imul64_one_operand_min_times_minus_one: rax=8000000000000000 rbx=ffffffffffffffff => rax=8000000000000000 rdx=0 f=CO
@ imul rax, rbx
  480fafc3
  SDM 2A IMUL
imul64_two_operand_truncates: rax=4000000000000000 rbx=2 => rax=8000000000000000 f=CO
imul64_two_operand_min_fits: rax=4000000000000000 rbx=fffffffffffffffe => rax=8000000000000000 f=co
@ imul eax, ebx, -3
  6bc3fd
  SDM 2A IMUL; 1 3.4.1.1
imul32_three_operand_imm8: rax=ffffffffffffffff rbx=5 => rax=fffffff1 f=co
@ imul ax, bx, 0x7fff
  6669c3ff7f
  SDM 2A IMUL; 1 3.4.1.1
imul16_three_operand_truncates: rax=1122334455667788 rbx=2 => rax=112233445566fffe f=CO
@ div bl
  f6f3
  SDM 2A DIV
div8: rax=1122334455660105 rbx=10 => rax=1122334455660510
@ div bx
  66f7f3
  SDM 2A DIV
div16: rdx=1122334455660001 rax=1122334455660001 rbx=2 => rax=1122334455668000 rdx=1122334455660001
@ div ebx
  f7f3
  SDM 2A DIV; 1 3.4.1.1
div32_zero_extends: rdx=ffffffff00000001 rax=ffffffff00000003 rbx=4 => rax=40000000 rdx=3
@ div rbx
  48f7f3
  SDM 2A DIV
div64_wide_dividend: rdx=1 rax=3 rbx=2 => rax=8000000000000001 rdx=1
div64_quotient_max: rdx=fffffffffffffffe rax=ffffffffffffffff rbx=ffffffffffffffff => rax=ffffffffffffffff rdx=fffffffffffffffe
@ div rbx
  !48f7f3
  SDM 2A DIV; 3A 7.15 Interrupt 0
div64_quotient_overflow: rdx=2 rax=0 rbx=2 => ! DE
@ mov r8d, 7; div rbx; mov r9d, 8
  41b807000000 !48f7f3 41b908000000
  SDM 2A DIV; 3A 7.15 Interrupt 0
div64_by_zero: rdx=0 rax=1 rbx=0 => r8=7 ! DE
@ div bl
  !f6f3
  SDM 2A DIV; 3A 7.15 Interrupt 0
div8_quotient_overflow: rax=1000 rbx=10 => ! DE
@ div dword ptr [rsi]
  !f736
  SDM 2A DIV; 3A 7.15 Interrupt 0
div32_by_zero_memory: rdx=0 rax=1 rsi=D m0=00000000ffffffff => ! DE
@ idiv bl
  f6fb
  SDM 2A IDIV Table 3-53
idiv8_minus128_fits: rax=0080 rbx=ff => rax=80
@ idiv bl
  !f6fb
  SDM 2A IDIV Table 3-53
idiv8_plus128_overflows: rax=ff80 rbx=ff => ! DE
@ idiv ebx
  f7fb
  SDM 2A IDIV; 2B SAR (-9 / 4 example)
idiv32_truncates_toward_zero: rdx=ffffffff rax=fffffff7 rbx=4 => rax=fffffffe rdx=ffffffff
@ idiv rbx
  48f7fb
  SDM 2A IDIV
idiv64_positive_by_negative: rdx=0 rax=7 rbx=fffffffffffffffe => rax=fffffffffffffffd rdx=1
@ idiv rbx
  !48f7fb
  SDM 2A IDIV; 3A 7.15 Interrupt 0
idiv64_min_by_minus_one_overflows: rdx=ffffffffffffffff rax=8000000000000000 rbx=ffffffffffffffff => ! DE
@ idiv bx
  66f7fb
  SDM 2A IDIV Table 3-53
idiv16_min_result_fits: rdx=ffff rax=8000 rbx=1 => rax=8000 rdx=0
@ idiv rbx
  48f7fb
  SDM 2A IDIV Table 3-53
idiv64_wide_min_fits: rdx=ffffffffffffffff rax=0 rbx=2 => rax=8000000000000000 rdx=0
";

const BIT_OPERATIONS: &str = r"
@ bt eax, ebx
  0fa3d8
  SDM 2A BT
bt32_register_offset_is_modulo: rax=80000000 rbx=3f f=Z => f=CZ
@ bt rax, rbx
  480fa3d8
  SDM 2A BT
bt64_register_offset_is_modulo: rax=1 rbx=40 f= => f=Cz
@ bt dword ptr [rsi], eax
  0fa306
  SDM 2A BT; 2A 3.1.1.9 Bit(BitBase,BitOffset)
bt_memory_positive_offset_beyond_operand: rsi=D rax=41 m0=0000000000000000020000 f= => f=Cz
@ bt qword ptr [rsi], rax
  480fa306
  SDM 2A BT; 2A 3.1.1.9
bt_memory_negative_offset: rsi=D+10 rax=ffffffffffffffff m0=000000000000000000000000000000800000000000000000 f= => f=Cz
@ bts qword ptr [rsi], rax
  480fab06
  SDM 2A BTS; 2A 3.1.1.9
bts_memory_negative_offset: rsi=D+10 rax=fffffffffffffff8 m0=000000000000000000000000000000000000000000000000 f=CZ => m0=000000000000000000000000000000010000000000000000 f=cZ
@ btr word ptr [rsi], ax
  660fb306
  SDM 2A BTR; 2A 3.1.1.9
btr16_memory_negative_16bit_offset: rsi=D+2 rax=7fffffffffffffff m0=ffffffff f= => m0=ff7fffff f=Cz
@ .byte 0x0f,0xba,0x26,0x21
  0fba2621
  SDM 2A BT
bt_imm8_memory_offset_is_masked: rsi=D m0=0200000000000000 f= => f=Cz
@ bts eax, 31
  0fbae81f
  SDM 2A BTS; 1 3.4.1.1
bts32_register_zero_extends: rax=ffffffff00000000 f= => rax=80000000 f=cz
@ btr rax, 63
  480fbaf03f
  SDM 2A BTR
btr64_register: rax=ffffffffffffffff f=Z => rax=7fffffffffffffff f=CZ
@ btc rax, rbx
  480fbbd8
  SDM 2A BTC
btc64_register: rax=0 rbx=7f f= => rax=8000000000000000 f=cz
@ lock btc dword ptr [rdi], 0
  f00fba3f00
  SDM 2A BTC
lock_btc_memory: rdi=D m0=ffffffff f= => m0=feffffff f=Cz
@ bsf rax, rbx
  480fbcc3
  SDM 2A BSF
bsf64: rax=0 rbx=8000000000000000 => rax=3f f=z
@ bsr rax, rbx
  480fbdc3
  SDM 2A BSR
bsr64: rax=0 rbx=8000000000000001 => rax=3f f=z
@ bsf eax, ebx
  0fbcc3
  SDM 2A BSF; 1 3.4.1.1
bsf32_zero_extends: rax=ffffffffffffffff rbx=ffffffff00000010 => rax=4 f=z
@ bsf rax, rbx
  480fbcc3
  SDM 2A BSF
bsf64_zero_source_keeps_destination: rax=1234567812345678 rbx=0 => f=Z
@ bsr rax, rbx
  480fbdc3
  SDM 2A BSR
bsr64_zero_source_keeps_destination: rax=1234567812345678 rbx=0 => f=Z
@ popcnt rax, rbx
  f3480fb8c3
  SDM 2B POPCNT
popcnt64: rax=0 rbx=ffffffffffffffff => rax=40 f=cpazso
@ popcnt eax, ebx
  f30fb8c3
  SDM 2B POPCNT; 1 3.4.1.1
popcnt32_zero: rax=ffffffffffffffff rbx=ffffffff00000000 => rax=0 f=cpaZso
@ tzcnt rax, rbx
  f3480fbcc3
  SDM 2B TZCNT
tzcnt64_zero: rax=0 rbx=0 => rax=40 f=Cz
@ tzcnt eax, ebx
  f30fbcc3
  SDM 2B TZCNT; 1 3.4.1.1
tzcnt32_lsb_set: rax=ffffffffffffffff rbx=1 => rax=0 f=cZ
@ lzcnt eax, ebx
  f30fbdc3
  SDM 2A LZCNT; 1 3.4.1.1
lzcnt32_zero: rax=ffffffffffffffff rbx=ffffffff00000000 => rax=20 f=Cz
@ lzcnt rax, rbx
  f3480fbdc3
  SDM 2A LZCNT
lzcnt64_msb_set: rax=1 rbx=8000000000000000 => rax=0 f=cZ
@ crc32 rax, qword ptr [rsi]; crc32 eax, byte ptr [rsi+8]; not eax
  f2480f38f106 f20f38f04608 f7d0
  SDM 2A CRC32 (polynomial 11EDC6F41H); check value of the digits 1 to 9
crc32c_check_string: rax=ffffffff rsi=D m0=313233343536373839 => rax=e3069283 f=*
@ crc32 eax, byte ptr [rsi]; crc32 eax, byte ptr [rsi+1]; crc32 eax, word ptr [rsi+2]; crc32 eax, dword ptr [rsi+4]; crc32 ebx, dword ptr [rsi+4]; crc32 rcx, qword ptr [rsi]
  f20f38f006 f20f38f04601 66f20f38f14602 f20f38f14604 f20f38f15e04 f2480f38f10e
  SDM 2A CRC32
crc32c_byte_and_qword_forms_agree: rax=0 rbx=0 rcx=0 rsi=D m0=0000000001000000 => f=* rax=dd45aab8 rbx=dd45aab8 rcx=dd45aab8
@ btc dword ptr [rdi], 0
  0fba3f00
  SDM 2A BTC
btc_memory_without_lock: rdi=D m0=ffffffff f= => m0=feffffff f=Cz
";

const CONDITIONS: &str = r"
@ cmp rax, rbx; seto [rdi]; setno [rdi+1]; setb [rdi+2]; setae [rdi+3]; sete [rdi+4]; setne [rdi+5]; setbe [rdi+6]; seta [rdi+7]; sets [rdi+8]; setns [rdi+9]; setp [rdi+10]; setnp [rdi+11]; setl [rdi+12]; setge [rdi+13]; setle [rdi+14]; setg [rdi+15]
  4839d8 0f9007 0f914701 0f924702 0f934703 0f944704 0f954705 0f964706 0f974707 0f984708 0f994709 0f9a470a 0f9b470b 0f9c470c 0f9d470d 0f9e470e 0f9f470f
  SDM 2B SETcc; 2A CMP
setcc_all_equal: rax=5 rbx=5 rdi=D m0=ffffffffffffffffffffffffffffffff => m0=00010001010001000001010000010100 f=cPaZso
setcc_all_unsigned_below_signed_greater: rax=7fffffffffffffff rbx=8000000000000000 rdi=D m0=ffffffffffffffffffffffffffffffff => m0=01000100000101000100010000010001 f=CPazSO
setcc_all_signed_less_unsigned_above: rax=8000000000000000 rbx=1 rdi=D m0=ffffffffffffffffffffffffffffffff => m0=01000001000100010001010001000100 f=cPAzsO
@ cmp eax, ebx; seto [rdi]; setno [rdi+1]; setb [rdi+2]; setae [rdi+3]; sete [rdi+4]; setne [rdi+5]; setbe [rdi+6]; seta [rdi+7]; sets [rdi+8]; setns [rdi+9]; setp [rdi+10]; setnp [rdi+11]; setl [rdi+12]; setge [rdi+13]; setle [rdi+14]; setg [rdi+15]
  39d8 0f9007 0f914701 0f924702 0f934703 0f944704 0f954705 0f964706 0f974707 0f984708 0f994709 0f9a470a 0f9b470b 0f9c470c 0f9d470d 0f9e470e 0f9f470f
  SDM 2B SETcc; 2A CMP
setcc_all_both_less: rax=1 rbx=2 rdi=D m0=ffffffffffffffffffffffffffffffff => m0=00010100000101000100010001000100 f=CPAzSo
@ cmp al, bl; seto [rdi]; setno [rdi+1]; setb [rdi+2]; setae [rdi+3]; sete [rdi+4]; setne [rdi+5]; setbe [rdi+6]; seta [rdi+7]; sets [rdi+8]; setns [rdi+9]; setp [rdi+10]; setnp [rdi+11]; setl [rdi+12]; setge [rdi+13]; setle [rdi+14]; setg [rdi+15]
  38d8 0f9007 0f914701 0f924702 0f934703 0f944704 0f954705 0f964706 0f974707 0f984708 0f994709 0f9a470a 0f9b470b 0f9c470c 0f9d470d 0f9e470e 0f9f470f
  SDM 2B SETcc; 2A CMP
setcc_all_both_greater_odd_parity: rax=3 rbx=2 rdi=D m0=ffffffffffffffffffffffffffffffff => m0=00010001000100010001000100010001 f=cpazso
@ cmp rax, rbx; mov ecx, 0; jo 1f; lea ecx, [rcx+1]; 1: jno 1f; lea ecx, [rcx+2]; 1: jb 1f; lea ecx, [rcx+4]; 1: jae 1f; lea ecx, [rcx+8]; 1: je 1f; lea ecx, [rcx+0x10]; 1: jne 1f; lea ecx, [rcx+0x20]; 1: jbe 1f; lea ecx, [rcx+0x40]; 1: ja 1f; lea ecx, [rcx+0x80]; 1: js 1f; lea ecx, [rcx+0x100]; 1: jns 1f; lea ecx, [rcx+0x200]; 1: jp 1f; lea ecx, [rcx+0x400]; 1: jnp 1f; lea ecx, [rcx+0x800]; 1: jl 1f; lea ecx, [rcx+0x1000]; 1: jge 1f; lea ecx, [rcx+0x2000]; 1: jle 1f; lea ecx, [rcx+0x4000]; 1: jg 1f; lea ecx, [rcx+0x8000]; 1: nop
  4839d8 b900000000 7003 8d4901 7103 8d4902 7203 8d4904 7303 8d4908 7403 8d4910 7503 8d4920 7603 8d4940 7706 8d8980000000 7806 8d8900010000 7906 8d8900020000 7a06 8d8900040000 7b06 8d8900080000 7c06 8d8900100000 7d06 8d8900200000 7e06 8d8900400000 7f06 8d8900800000 90
  SDM 2A Jcc; 2A LEA (no flags)
jcc_all_signed_less_unsigned_above: rax=8000000000000000 rbx=1 => rcx=a956 f=cPAzsO
@ cmp rax, rbx; mov ecx, 0; jo 1f; lea ecx, [rcx+1]; 1: jno 1f; lea ecx, [rcx+2]; 1: jb 1f; lea ecx, [rcx+4]; 1: jae 1f; lea ecx, [rcx+8]; 1: je 1f; lea ecx, [rcx+0x10]; 1: jne 1f; lea ecx, [rcx+0x20]; 1: jbe 1f; lea ecx, [rcx+0x40]; 1: ja 1f; lea ecx, [rcx+0x80]; 1: js 1f; lea ecx, [rcx+0x100]; 1: jns 1f; lea ecx, [rcx+0x200]; 1: jp 1f; lea ecx, [rcx+0x400]; 1: jnp 1f; lea ecx, [rcx+0x800]; 1: jl 1f; lea ecx, [rcx+0x1000]; 1: jge 1f; lea ecx, [rcx+0x2000]; 1: jle 1f; lea ecx, [rcx+0x4000]; 1: jg 1f; lea ecx, [rcx+0x8000]; 1: nop
  4839d8 b900000000 7003 8d4901 7103 8d4902 7203 8d4904 7303 8d4908 7403 8d4910 7503 8d4920 7603 8d4940 7706 8d8980000000 7806 8d8900010000 7906 8d8900020000 7a06 8d8900040000 7b06 8d8900080000 7c06 8d8900100000 7d06 8d8900200000 7e06 8d8900400000 7f06 8d8900800000 90
  SDM 2A Jcc
jcc_all_equal: rax=9 rbx=9 => rcx=99a5 f=cPaZso
@ mov ecx, 1; cmp eax, ebx; mov r8d, 0; mov r9d, 0; cmovb r8, rcx; cmova r9, rcx; mov r10d, 0; mov r11d, 0; cmovl r10, rcx; cmovg r11, rcx; mov r12d, 0; mov r13d, 0; cmovo r12, rcx; cmovs r13, rcx
  b901000000 39d8 41b800000000 41b900000000 4c0f42c1 4c0f47c9 41ba00000000 41bb00000000 4c0f4cd1 4c0f4fd9 41bc00000000 41bd00000000 4c0f40e1 4c0f48e9
  SDM 2A CMOVcc
cmov_all_unsigned_below_signed_greater: rax=1 rbx=80000000 => rcx=1 r8=1 r9=0 r10=0 r11=1 r12=1 r13=1 f=CpazSO
@ mov eax, 0; jrcxz 1f; mov eax, 1; 1: nop
  b800000000 e305 b801000000 90
  SDM 2A Jcc
jrcxz_tests_all_64_bits: rcx=100000000 => rax=1 f=*
jrcxz_sees_bit_63: rcx=8000000000000000 => rax=1 f=*
jrcxz_taken_at_zero_keeps_rcx: rcx=0 => rax=0 rcx=0 f=*
@ mov eax, 0; jecxz 1f; mov eax, 1; 1: nop
  b800000000 67e305 b801000000 90
  SDM 2A Jcc
jecxz_tests_low_32_bits: rcx=100000000 => rax=0 f=*
@ 1: lea rax, [rax+1]; loop 1b
  488d4001 e2fa
  SDM 2A LOOP
loop_decrements_rcx_without_flags: rax=0 rcx=3 => rax=3 rcx=0 f=*
@ 1: lea rax, [rax+1]; loopne 1b
  488d4001 e0fa
  SDM 2A LOOP
loopne_stops_on_zero_flag: rax=0 rcx=5 f=Z => rax=1 rcx=4 f=*
@ mov eax, 0; loop 1f; mov eax, 1; 1: nop
  b800000000 e205 b801000000 90
  SDM 2A LOOP
loop_from_zero_wraps_and_branches: rcx=0 => rax=0 rcx=ffffffffffffffff f=*
loop_at_one_falls_through: rcx=1 => rax=1 rcx=0 f=*
loop_counts_all_64_bits: rcx=100000000 => rax=0 rcx=ffffffff f=*
@ mov eax, 0; addr32 loop 1f; mov eax, 1; 1: nop
  b800000000 67e205 b801000000 90
  SDM 2A LOOP
addr32loop_decrements_ecx_preserving_high_bits: rcx=100000000 => rax=0 rcx=1ffffffff f=*
addr32loop_at_one_falls_through: rcx=1 => rax=1 rcx=0 f=*
addr32loop_wraps_ecx_at_zero: rcx=0 => rax=0 rcx=ffffffff f=*
@ mov eax, 0; loope 1f; mov eax, 1; 1: nop
  b800000000 e105 b801000000 90
  SDM 2A LOOP
loope_taken_with_zf: rcx=2 f=Z => rax=0 rcx=1 f=*
loope_not_taken_without_zf: rcx=2 f=CPASO => rax=1 rcx=1 f=*
loope_count_expires_with_zf: rcx=1 f=Z => rax=1 rcx=0 f=*
@ mov eax, 0; loopne 1f; mov eax, 1; 1: nop
  b800000000 e005 b801000000 90
  SDM 2A LOOP
loopne_taken_without_zf: rcx=2 f=CPASO => rax=0 rcx=1 f=*
loopne_not_taken_with_zf: rcx=2 f=Z => rax=1 rcx=1 f=*
loopne_count_expires_without_zf: rcx=1 => rax=1 rcx=0 f=*
";

const STACK_AND_CALLS: &str = r"
@ push -2; pop rax
  6afe 58
  SDM 2B PUSH
push_imm8_sign_extends: rax=0 => rax=fffffffffffffffe f=*
@ push rsp; pop rax
  54 58
  SDM 2B PUSH
push_rsp_pushes_old_value: rax=0 => rax=S f=*
@ push rax; pop rsp
  50 5c
  SDM 2B POP
pop_rsp_takes_popped_value: rax=S-100 => rsp=S-100 f=*
@ push rax; push 0; pop qword ptr [rsp]; pop rbx
  50 6a00 8f0424 5b
  SDM 2B POP
pop_memory_address_uses_incremented_rsp: rax=77 rbx=1 => rbx=0 f=*
@ push rax; push qword ptr [rsp]; pop rbx; pop rcx
  50 ff3424 5b 59
  SDM 2B PUSH
push_memory_address_uses_old_rsp: rax=77 rbx=1 rcx=1 => rbx=77 rcx=77 f=*
@ push ax; lea rbx, [rsp]; pop cx
  6650 488d1c24 6659
  SDM 2B PUSH
push16_moves_rsp_by_two: rax=1234 rcx=1122334455667788 rbx=0 => rbx=S-2 rcx=1122334455661234 f=*
@ call 1f; jmp 2f; 1: mov rax, [rsp]; ret; 2: nop
  e802000000 eb05 488b0424 c3 90
  SDM 2A CALL; 2B RET
call_ret_round_trip: rax=0 => rax=C+5 f=*
@ lea rax, [rip+1f]; call rax; jmp 2f; 1: mov ebx, 5; ret; 2: nop
  488d0504000000 ffd0 eb06 bb05000000 c3 90
  SDM 2A CALL
call_indirect_register: rbx=0 => rax=C+0b rbx=5 f=*
@ push 1; push 2; call 1f; jmp 2f; 1: ret 16; 2: nop
  6a01 6a02 e802000000 eb03 c21000 90
  SDM 2B RET
ret_imm16_releases_arguments: => f=*
@ enter 0x20, 0; lea rax, [rsp]; mov rcx, rbp; leave
  c8200000 488d0424 4889e9 c9
  SDM 2A ENTER; 2A LEAVE
enter_leave_round_trip: rbp=1234 => rax=S-28 rcx=S-8 f=*
";

const STRINGS: &str = r"
@ cld; movsb
  fc a4
  SDM 2B MOVS
movsb_forward: rsi=D rdi=D+8 m0=aa m8=00 => rsi=D+1 rdi=D+9 m8=aa f=*
@ cld; rep movsb
  fc f3a4
  SDM 2B MOVS; 2B REP
rep_movsq_overlap_propagates: rsi=D rdi=D+1 rcx=4 m0=1122334455 => rsi=D+4 rdi=D+5 rcx=0 m0=1111111111 f=*
@ cld; rep stosd
  fc f3ab
  SDM 2B STOS; 2B REP
rep_stosd_forward: rdi=D rax=ffffffff11223344 rcx=2 m0=000000000000000000 => rdi=D+8 rcx=0 m0=443322114433221100 f=*
@ std; rep movsw; cld
  fd f366a5 fc
  SDM 2B MOVS; 1 3.4.3.2
rep_movsw_backward: rsi=D+2 rdi=D+a rcx=2 m0=11223344 m8=0000000000 => rsi=D-2 rdi=D+6 rcx=0 m8=1122334400 f=*
@ cld; rep movsq
  fc f348a5
  SDM 2B REP
rep_movs_zero_count_touches_nothing: rsi=U rdi=U rcx=0 => f=*
@ cld; lodsw
  fc 66ad
  SDM 2A LODS; 1 3.4.1.1
lodsw_preserves_upper48: rsi=D rax=1122334455667788 m0=feca => rsi=D+2 rax=112233445566cafe f=*
@ cld; lodsd
  fc ad
  SDM 2A LODS; 1 3.4.1.1
lodsd_zero_extends: rsi=D rax=1122334455667788 m0=efbeadde => rsi=D+4 rax=deadbeef f=*
@ cld; repe cmpsb
  fc f3a6
  SDM 2A CMPS; 2B REPE
repe_cmpsb_stops_at_difference: rsi=D rdi=D+8 rcx=8 m0=0102030501020304 m8=0102030401020304 => rsi=D+4 rdi=D+c rcx=4 f=cpazso
repe_cmpsb_zero_count_keeps_flags: rsi=U rdi=U rcx=0 => f=*
@ cld; cmpsb
  fc a6
  SDM 2A CMPS
cmpsb_is_rsi_minus_rdi: rsi=D rdi=D+8 m0=00 m8=01 => rsi=D+1 rdi=D+9 f=CPAzSo
@ cld; repne scasb
  fc f2ae
  SDM 2B SCAS; 2B REPNE
repne_scasb_finds_byte: rdi=D rax=33 rcx=8 m0=1122334455667788 => rdi=D+3 rcx=5 f=cPaZso
@ cld; repne scasd
  fc f2af
  SDM 2B SCAS; 2B REPNE
repne_scasd_exhausts_count: rdi=D rax=2 rcx=2 m0=0100000003000000 => rdi=D+8 rcx=0 f=CPAzSo
@ cld; addr32 rep movsb
  fc 67f3a4
  SDM 2B REP; 2B MOVS
rep_movsb_addr32_uses_32bit_registers: rsi=ffffffff00000000+D rdi=ffffffff00000000+D+8 rcx=ffffffff00000002 m0=aabb m8=0000 => rsi=D+2 rdi=D+a rcx=0 m8=aabb f=*
@ cld; rep movsb byte ptr es:[rdi], byte ptr fs:[rsi]
  fc f364a4
  SDM 2B MOVS; 3A 3.4.4
fs_rep_movsb_overrides_source_only: rsi=8 rdi=D rcx=2 fs8=a1a2 m0=0000 => rsi=a rdi=D+2 rcx=0 m0=a1a2 f=*
@ rep movsb
  f3a4
  SDM 2B MOVS; 2B REP
rep_movsb_overlap_propagates_df_clear: rsi=D rdi=D+1 rcx=4 m0=1122334455 => rsi=D+4 rdi=D+5 rcx=0 m0=1111111111 f=*
@ rep stosd
  f3ab
  SDM 2B STOS; 2B REP
rep_stosd_df_clear: rdi=D rax=ffffffff11223344 rcx=2 m0=000000000000000000 => rdi=D+8 rcx=0 m0=443322114433221100 f=*
@ rep movsq
  f348a5
  SDM 2B REP
rep_movsq_zero_count_df_clear: rsi=U rdi=U rcx=0 => f=*
@ lodsd
  ad
  SDM 2A LODS; 1 3.4.1.1
lodsd_zero_extends_df_clear: rsi=D rax=1122334455667788 m0=efbeadde => rsi=D+4 rax=deadbeef f=*
@ repe cmpsb
  f3a6
  SDM 2A CMPS; 2B REPE
repe_cmpsb_stops_at_difference_df_clear: rsi=D rdi=D+8 rcx=8 m0=0102030501020304 m8=0102030401020304 => rsi=D+4 rdi=D+c rcx=4 f=cpazso
@ repne scasb
  f2ae
  SDM 2B SCAS; 2B REPNE
repne_scasb_finds_byte_df_clear: rdi=D rax=33 rcx=8 m0=1122334455667788 => rdi=D+3 rcx=5 f=cPaZso
@ rep movsb
  !f3a4
  SDM 2B REP; 3A 7.5
rep_movsb_fault_df_clear: rsi=D rdi=U-4 rcx=10 m0=0102030405060708 => rsi=D+4 rdi=U rcx=c m1ffc=01020304 f=* ! PFW U
@ rep stosq
  !f348ab
  SDM 2B REP; 3A 7.5
rep_stosq_fault_df_clear: rdi=U-10 rcx=5 rax=1122334455667788 => rdi=U rcx=3 m1ff0=88776655443322118877665544332211 f=* ! PFW U
@ repe cmpsb
  !f3a6
  SDM 2B REPE (EFLAGS restored on a fault)
repe_cmpsb_fault_restores_flags_df_clear: rsi=D rdi=U-2 rcx=8 m0=0102 m1ffe=0102 => rsi=D+2 rdi=U rcx=6 f=* ! PFR U
";

const FS_GS: &str = r"
@ mov rax, fs:[0x28]
  64488b042528000000
  SDM 3A 3.4.4; 1 3.4.2.1
fs_load_absolute: rax=0 fs28=0102030405060708 => rax=0807060504030201 f=*
@ mov eax, gs:[rbx+rcx*4+8]
  658b448b08
  SDM 3A 3.4.4
gs_load_base_index_disp: rax=ffffffffffffffff rbx=10 rcx=2 gs20=78563412 => rax=12345678 f=*
@ mov byte ptr gs:[rbx], 0x5a
  65c6035a
  SDM 3A 3.4.4
gs_store_negative_effective_address_wraps: rbx=fffffffffffffff0 gsbase=GSB+20 gs10=00 => gs10=5a f=*
@ mov rax, fs:[ebx]
  6467488b03
  SDM 3A 3.4.4; 1 3.3.7
fs_addr32_truncates_before_adding_base: rax=0 rbx=ffffffff00000010 fs10=1122334455667788 => rax=8877665544332211 f=*
@ lea rax, fs:[rbx+4]
  64488d4304
  SDM 2A LEA
lea_ignores_fs_base: rax=0 rbx=10 => rax=14 f=*
@ add dword ptr fs:[rbx], 1
  64830301
  SDM 3A 3.4.4; 2A ADD
fs_rmw_add: rbx=4 fs4=ffffffff => fs4=00000000 f=CPAZso
@ lock xadd gs:[rbx], ecx
  65f00fc10b
  SDM 3A 3.4.4; 2B XADD
gs_lock_xadd: rbx=8 rcx=5 gs8=03000000 => rcx=3 gs8=08000000 f=cpazso
@ movups xmm3, gs:[rbx+1]
  650f105b01
  SDM 3A 3.4.4
gs_movups_load: rbx=0 gs1=00112233445566778899aabbccddeeff => x3=b:00,11,22,33,44,55,66,77,88,99,aa,bb,cc,dd,ee,ff f=*
@ mov rax, fs:[rsp]
  64488b0424
  SDM 3A 3.4.4
fs_override_on_rsp_base: rsp=18 rax=0 fs18=efcdab8967452301 => rax=0123456789abcdef f=*
@ mov eax, ds:[rsi]
  3e8b06
  SDM 3A 3.2.4
ds_override_adds_no_base: rsi=D rax=0 m0=44332211 => rax=11223344 f=*
@ mov eax, cs:[rsi]
  2e8b06
  SDM 3A 3.2.4
cs_override_adds_no_base: rsi=D rax=0 m0=44332211 => rax=11223344 f=*
@ lea rax, [rip+1f]; mov fs:[0], rax; call fs:[0]; jmp 2f; 1: mov ebx, 5; ret; 2: nop
  488d0513000000 644889042500000000 64ff142500000000 eb06 bb05000000 c3 90
  SDM 2A CALL; 3A 3.4.4
fs_call_memory_target: rbx=0 fs0=0000000000000000 => rbx=5 rax=C+1a fs0=1a00400000000000 f=*
@ mov rax, fs:[rbx]
  !64488b03
  SDM 3A 3.4.4; 3A 7.15 Interrupt 14
fs_fault_reports_linear_address: rbx=U-FSB => ! PFR U
@ xadd gs:[rbx], ecx
  650fc10b
  SDM 3A 3.4.4; 2B XADD
gs_xadd_without_lock: rbx=8 rcx=5 gs8=03000000 => rcx=3 gs8=08000000 f=cpazso
@ rep movsb byte ptr es:[rdi], byte ptr fs:[rsi]
  f364a4
  SDM 2B MOVS; 3A 3.4.4
fs_rep_movsb_overrides_source_only_df_clear: rsi=8 rdi=D rcx=2 fs8=a1a2 m0=0000 => rsi=a rdi=D+2 rcx=0 m0=a1a2 f=*
";

/// MOV r/m, imm (opcodes C6 /0 and C7 /0), issue #194.
///
/// Memory-form encodings came from Apple clang's assembler. The register forms
/// of C6/C7 are the long alternatives to B0+r and B8+r, which that assembler
/// never emits, so they were written by hand from the opcode map (ModRM
/// `11 000 rm`). Expected values follow SDM 2B MOV, where the imm32 of the
/// 64-bit form is sign-extended, and were computed by hand before the first run,
/// without reading how the interpreter or the DBT execute C6 and C7. The author is
/// an AI model, as for the rest of this file. Both engines already agreed with
/// every case, so this group closes a coverage gap and fixes no defect.
const IMMEDIATE_STORES: &str = r"
@ mov byte ptr [rdi], 0x80
  c60780
  SDM 2B MOV (C6 /0)
store_byte_base: rdi=D m0=aaaaaaaa => m0=80aaaaaa f=*
@ mov word ptr [rdi], 0x8001
  66c7070180
  SDM 2B MOV (C7 /0, 66 prefix)
store_word_base: rdi=D m0=aaaaaaaa => m0=0180aaaa f=*
@ mov dword ptr [rdi], 0x80000001
  c70701000080
  SDM 2B MOV (C7 /0)
store_dword_base_is_not_sign_extended: rdi=D m0=aaaaaaaaaaaaaaaa => m0=01000080aaaaaaaa f=*
@ mov qword ptr [rdi], -0x7fffffff
  48c70701000080
  SDM 2B MOV (REX.W C7 /0, imm32 sign-extended to 64 bits)
store_qword_negative_immediate_sign_extends: rdi=D m0=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa => m0=01000080ffffffffaaaaaaaaaaaaaaaa f=*
@ mov qword ptr [rdi], 1
  48c70701000000
  SDM 2B MOV (REX.W C7 /0)
store_qword_positive_immediate_clears_upper_half: rdi=D m0=ffffffffffffffffaaaaaaaaaaaaaaaa => m0=0100000000000000aaaaaaaaaaaaaaaa f=*
@ mov qword ptr [rdi+rcx*8+0x10], -2
  48c744cf10feffffff
  SDM 2B MOV; 2A 2.1.5 (SIB, disp8)
store_qword_sib_scale_8_disp8: rdi=D rcx=2 m20=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa => m20=feffffffffffffffaaaaaaaaaaaaaaaa f=*
@ mov dword ptr [rdi+0x7f], 0x11223344
  c7477f44332211
  SDM 2B MOV; 2A 2.1.5 (disp8, largest positive)
store_dword_disp8_positive_limit: rdi=D m7e=aaaaaaaaaaaaaaaaaaaa => m7e=aa44332211aaaaaaaaaa f=*
@ mov dword ptr [rdi-0x80], 0x11223344
  c7478044332211
  SDM 2B MOV; 2A 2.1.5 (disp8 is sign-extended)
store_dword_disp8_negative_limit: rdi=D+80 m0=aaaaaaaaaaaaaaaa => m0=44332211aaaaaaaa f=*
@ mov dword ptr [rdi+0x100], 0x11223344
  c7870001000044332211
  SDM 2B MOV; 2A 2.1.5 (disp32)
store_dword_disp32: rdi=D m100=aaaaaaaaaaaaaaaa => m100=44332211aaaaaaaa f=*
@ mov byte ptr [r9+r10*2+1], 7
  43c644510107
  SDM 2B MOV; 2A 2.1.5 (REX.X and REX.B)
store_byte_rex_base_and_index: r9=D+10 r10=8 m20=aaaaaaaa => m20=aa07aaaa f=*
@ mov qword ptr [r12], 5
  49c7042405000000
  SDM 2B MOV; 2A 2.1.5 (R12 needs a SIB byte)
store_qword_r12_base: r12=D+30 m30=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa => m30=0500000000000000aaaaaaaaaaaaaaaa f=*
@ mov qword ptr [r13], 5
  49c7450005000000
  SDM 2B MOV; 2A 2.1.5 (R13 with mod 00 would be RIP-relative, so disp8 0)
store_qword_r13_base: r13=D+40 m40=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa => m40=0500000000000000aaaaaaaaaaaaaaaa f=*
@ mov word ptr [rsp+8], 0x1234
  66c74424083412
  SDM 2B MOV; 2A 2.1.5 (RSP needs a SIB byte)
store_word_rsp_base: rsp=D+58 m60=aaaaaaaa => m60=3412aaaa f=*
@ mov byte ptr [rbp+2], 0x7f
  c645027f
  SDM 2B MOV
store_byte_rbp_disp8: rbp=D+70 m72=aaaa => m72=7faa f=*
@ mov byte ptr [rdi+rcx], -1
  c6040fff
  SDM 2B MOV
store_byte_base_plus_index: rdi=D+80 rcx=5 m84=aaaaaaaa => m84=aaffaaaa f=*
@ mov word ptr [r8+r9*4+0x20], 0x7ffe
  6643c7448820fe7f
  SDM 2B MOV; 2A 2.1.5
store_word_r8_r9_scaled: r8=D r9=10 m60=aaaaaaaa => m60=fe7faaaa f=*
@ mov eax, 0x80000001
  c7c001000080
  SDM 2B MOV (C7 /0, register form); 1 3.4.1.1
register_dword_zero_extends: rax=ffffffffffffffff => rax=0000000080000001 f=*
@ mov ax, 0x8001
  66c7c00180
  SDM 2B MOV; 1 3.4.1.1
register_word_keeps_upper_bits: rax=1122334455667788 => rax=1122334455668001 f=*
@ mov rax, -2
  48c7c0feffffff
  SDM 2B MOV (REX.W C7 /0, register form)
register_qword_sign_extends: rax=0 => rax=fffffffffffffffe f=*
@ mov r10, 0x7fffffff
  49c7c2ffffff7f
  SDM 2B MOV
register_qword_rex_b_positive: r10=ffffffffffffffff => r10=000000007fffffff f=*
@ mov r8d, -1
  41c7c0ffffffff
  SDM 2B MOV; 1 3.4.1.1
register_dword_rex_b_zero_extends: r8=1122334455667788 => r8=00000000ffffffff f=*
@ mov al, 0x80
  c6c080
  SDM 2B MOV (C6 /0, register form)
register_byte_al: rax=1122334455667788 => rax=1122334455667780 f=*
@ mov ah, 5
  c6c405
  SDM 2B MOV; 1 3.4.1.1 (no REX: ModRM 4 is AH)
register_byte_ah: rax=1122334455667788 => rax=1122334455660588 f=*
@ mov sil, 3
  40c6c603
  SDM 2B MOV; 1 3.4.1.1 (a REX prefix makes ModRM 6 SIL)
register_byte_sil: rsi=1122334455667788 => rsi=1122334455667703 f=*
@ mov r9b, 4
  41c6c104
  SDM 2B MOV
register_byte_r9b: r9=1122334455667788 => r9=1122334455667704 f=*
@ mov byte ptr [rdi], 0x80
  !c60780
  SDM 3A 7.15 Interrupt 14
store_byte_unmapped: rdi=U => ! PFW U
store_byte_readonly: rdi=R+8 => ! PFW R+8
@ mov word ptr [rdi], 0x8001
  !66c7070180
  SDM 3A 7.15 Interrupt 14
store_word_unmapped: rdi=U => ! PFW U
store_word_readonly: rdi=R+8 => ! PFW R+8
@ mov dword ptr [rdi], 0x80000001
  !c70701000080
  SDM 3A 7.15 Interrupt 14
store_dword_unmapped: rdi=U => ! PFW U
store_dword_readonly: rdi=R+8 => ! PFW R+8
@ mov qword ptr [rdi], -0x7fffffff
  !48c70701000080
  SDM 3A 7.15 Interrupt 14
store_qword_unmapped: rdi=U => ! PFW U
store_qword_readonly: rdi=R+8 => ! PFW R+8
@ C6 with ModRM reg field 1 (no such instruction)
  !c60f01
  SDM 2B MOV (C6 is defined only as /0); 3A 7.15 Interrupt 6
c6_reg_field_1_is_ud: rdi=D m0=aaaaaaaa => ! UD
@ C7 with ModRM reg field 1 (no such instruction)
  !c70f01000000
  SDM 2B MOV (C7 is defined only as /0); 3A 7.15 Interrupt 6
c7_reg_field_1_is_ud: rdi=D m0=aaaaaaaa => ! UD
";

/// MOV between the accumulator and a 64-bit absolute address, `A0`-`A3`
/// (#428). The address follows the opcode in place of ModRM, eight bytes with
/// the default address size, and FS or GS may override the segment.
const MOV_MOFFS: &str = r"
@ movabs rax, [0x500000]
  48a10000500000000000
  SDM 2B MOV; 2A 2.2.1.4
mov_moffs64_load: rax=0 m0=0102030405060708 => rax=0807060504030201 f=*
@ movabs [0x500003], al
  a20300500000000000
  SDM 2B MOV; 2A 2.2.1.4
mov_moffs8_store: rax=77 m0=00000000 => m0=00000077 f=*
@ movabs al, byte ptr [0x500001]
  a00100500000000000
  SDM 2B MOV; 1 3.4.1.1
moffs8_load_keeps_upper_bits: rax=1122334455667788 m0=00ab => rax=11223344556677ab f=*
@ movabs ax, word ptr [0x500000]
  66a10000500000000000
  SDM 2B MOV; 1 3.4.1.1
moffs16_load_keeps_upper_bits: rax=1122334455667788 m0=3412 => rax=1122334455661234 f=*
@ movabs eax, dword ptr [0x500000]
  a10000500000000000
  SDM 2B MOV; 1 3.4.1.1
moffs32_load_zero_extends: rax=ffffffffffffffff m0=78563412 => rax=12345678 f=*
@ movabs byte ptr [0x500003], al
  a20300500000000000
  SDM 2B MOV
moffs8_store_writes_one_byte: rax=ffffffffffffff5a m0=1111111111 => m0=1111115a11 f=*
@ movabs word ptr [0x500002], ax
  66a30200500000000000
  SDM 2B MOV
moffs16_store: rax=1122334455667788 m0=0000000000000000 => m0=0000887700000000 f=*
@ movabs dword ptr [0x500004], eax
  a30400500000000000
  SDM 2B MOV
moffs32_store: rax=1122334455667788 m0=0000000000000000 => m0=0000000088776655 f=*
@ movabs qword ptr [0x500001], rax
  48a30100500000000000
  SDM 2B MOV
moffs64_store_unaligned: rax=1122334455667788 m0=ff00000000000000ff => m0=ff8877665544332211 f=*
@ .byte 0x49,0xa1,0x00,0x00,0x50,0x00,0x00,0x00,0x00,0x00
  49a10000500000000000
  SDM 2A 2.2.1.2; 2B MOV
moffs_rex_b_selects_no_register: rax=0 r8=5 m0=0102030405060708 => rax=0807060504030201 f=*
@ movabs rax, qword ptr fs:[0x28]
  6448a12800000000000000
  SDM 3A 3.4.4; 2B MOV
fs_moffs64_load: rax=0 fs28=0102030405060708 => rax=0807060504030201 f=*
@ movabs eax, dword ptr gs:[0x10]
  65a11000000000000000
  SDM 3A 3.4.4; 2B MOV
gs_moffs32_load: rax=ffffffffffffffff gs10=78563412 => rax=12345678 f=*
@ movabs byte ptr gs:[0xfffffffffffffff0], al
  65a2f0ffffffffffffff
  SDM 3A 3.4.4; 2B MOV
gs_moffs8_store_wraps_below_the_base: rax=5a gsbase=GSB+20 gs10=00 => gs10=5a f=*
@ movabs eax, dword ptr [0x502000]
  !a10020500000000000
  SDM 3A 7.15 Interrupt 14
moffs_load_unmapped: rax=5 => ! PFR U
@ movabs byte ptr [0x520000], al
  !a20000520000000000
  SDM 3A 7.15 Interrupt 14
moffs_store_readonly_page: rax=5a => ! PFW R
@ movabs rax, qword ptr [0x501ffc]
  !48a1fc1f500000000000
  SDM 3A 5.7 (the address with no translation); 3A 7.15 Interrupt 14
moffs_load_crossing_into_unmapped_page: rax=5 => ! PFR U
@ movabs rax, qword ptr [0x800000000000]
  !48a10000000000800000
  SDM 1 3.3.7.1; 2B MOV
moffs_noncanonical_load_faults: rax=5 => ! GP
@ movabs qword ptr [0x800000000000], rax
  !48a30000000000800000
  SDM 1 3.3.7.1; 2B MOV
moffs_noncanonical_store_faults: rax=5 => ! GP
";

const DECODING: &str = r"
@ mov eax, [ebx]
  678b03
  SDM 1 3.3.7
addr32_load_truncates_effective_address: rbx=ffffffff00000000+D rax=0 m0=44332211 => rax=11223344 f=*
@ mov eax, [ebx+ecx]
  678b040b
  SDM 1 3.3.7
addr32_sum_wraps_at_32_bits: rbx=ffff0000 rcx=10000+D rax=0 m0=44332211 => rax=11223344 f=*
@ .byte 0x48,0x66,0x01,0xd8
  486601d8
  SDM 2A 2.2.1
rex_not_adjacent_to_opcode_is_ignored: rax=112233445566ffff rbx=1 => rax=1122334455660000 f=CPAZso
@ .byte 0x41,0x66,0x01,0xd8
  416601d8
  SDM 2A 2.2.1
ignored_rex_b_does_not_select_r8: rax=112233445566ffff rbx=1 r8=5 => rax=1122334455660000 f=CPAZso
@ .byte 0x48,0x64,0x8b,0x03
  48648b03
  SDM 2A 2.2.1; 1 3.4.1.1
ignored_rex_w_before_segment_prefix_loads_32_bits: rax=ffffffffffffffff rbx=8 fs8=1122334455667788 => rax=44332211 f=*
@ .byte 0x41,0x66,0x41,0x01,0xd8
  41664101d8
  SDM 2A 2.2.1
rex_after_ignored_rex_applies: rax=7 rbx=1 r8=112233445566ffff => r8=1122334455660000 f=CPAZso
@ .byte 0x66,0x48,0x01,0xd8
  664801d8
  SDM 2A 2.2.1.2
rexw_overrides_66: rax=112233445566ffff rbx=1 => rax=1122334455670000 f=cPAzso
@ .byte 0x67,0x64,0xf0,0x48,0x81,0x84,0x58,0x00,0x01,0x00,0x00,0x44,0x33,0x22,0x11
  6764f0488184580001000044332211
  SDM 2A 2.2.1 (15-byte limit)
fifteen_byte_instruction_executes: rax=ffffffff00000010 rbx=8 fs120=0000000000000000 => fs120=4433221100000000 f=cPazso
@ ud2
  !0f0b
  SDM 2B UD; 3A 7.15 Interrupt 6
ud2: => ! UD
@ .byte 0x06
  !06
  SDM 2B PUSH (PUSH ES invalid in 64-bit mode)
invalid_opcode_06_in_64bit_mode: => ! UD
@ .byte 0xf0,0x01,0xd8
  !f001d8
  SDM 2A LOCK
lock_on_register_destination_is_ud: => ! UD
@ .byte 0xf0,0x89,0x07
  !f08907
  SDM 2A LOCK
lock_on_mov_is_ud: rdi=D => ! UD
@ .byte 0xf0,0x39,0x07
  !f03907
  SDM 2A LOCK
lock_on_cmp_is_ud: rdi=D => ! UD
@ .byte 0x48,0x8d,0xc3
  !488dc3
  SDM 2A LEA
lea_register_source_is_ud: => ! UD
@ add qword ptr fs:[rax+rbx*2+0x100], 0x11223344
  64488184580001000044332211
  SDM 3A 3.4.4; 2A 2.2.1
thirteen_byte_fs_add_imm32: rax=10 rbx=8 fs120=0000000000000000 => fs120=4433221100000000 f=cPazso
";

/// Single-thread baseline for the fences (#199). Each engine completes every
/// load and store of an instruction before the next instruction starts, so the
/// cases only require that a fence changes nothing and that accesses on either
/// side of it happen in program order. Nothing here involves a second thread.
const FENCES: &str = r"
@ mov [rdi], rax; mfence; mov rbx, [rdi]
  488907 0faef0 488b1f
  SDM 2B MFENCE
mfence_store_is_visible_to_a_later_load: rdi=D rax=1122334455667788 m0=0000000000000000 => rbx=1122334455667788 m0=8877665544332211 f=*
@ mov [rdi], rax; sfence; mov rbx, [rdi+8]
  488907 0faef8 488b5f08
  SDM 2B SFENCE
sfence_after_a_store_keeps_other_memory: rdi=D rax=1 m0=0000000000000000 m8=aabbccddeeff0011 => rbx=1100ffeeddccbbaa m0=0100000000000000 f=*
@ mov rbx, [rdi]; lfence; mov [rdi], rax
  488b1f 0faee8 488907
  SDM 2B LFENCE
lfence_load_precedes_a_later_store: rdi=D rax=5 m0=0200000000000000 => rbx=2 m0=0500000000000000 f=*
@ mfence; lfence; sfence
  0faef0 0faee8 0faef8
  SDM 2B MFENCE; 2B LFENCE; 2B SFENCE
fences_change_no_register_or_flag: rax=1122334455667788 rbx=99aabbccddeeff00 => f=*
@ .byte 0x0f,0xae,0xf5; .byte 0x0f,0xae,0xeb; .byte 0x0f,0xae,0xff
  0faef5 0faeeb 0faeff
  SDM 2B MFENCE; 2B LFENCE; 2B SFENCE (the r/m field is ignored)
fences_ignore_the_rm_field: rax=1122334455667788 => f=*
";

/// FNINIT, the only x87 instruction (#378). The three words it sets are all the
/// x87 state there is: no data register, pointer or last opcode is modelled, and
/// nothing can read the words back yet, so the cases look at guest state.
const X87_INIT: &str = r"
@ fninit
  dbe3
  SDM 2A FINIT/FNINIT (Operation); 1 8.1.5 (control word 037FH); 1 8.1.7 (tag FFFFH)
fninit_sets_control_status_and_tag: fcw=0040 fsw=3a41 ftw=0000 => fcw=037f fsw=0 ftw=ffff f=*
fninit_from_every_bit_set: fcw=ffff fsw=ffff ftw=0000 => fcw=037f fsw=0 ftw=ffff f=*
fninit_from_every_bit_clear: fcw=0 fsw=0 ftw=0 => fcw=037f fsw=0 ftw=ffff f=*
fninit_twice_is_the_same: fcw=037f fsw=0 ftw=ffff => fcw=037f fsw=0 ftw=ffff f=*
fninit_from_the_harness_default: => fcw=037f fsw=0 ftw=ffff f=*
@ fninit
  dbe3
  SDM 2A FINIT/FNINIT (the x87 words only; Flags Affected: C0 to C3 cleared, which are status-word bits)
fninit_keeps_registers_flags_xmm_and_mxcsr: rax=1122334455667788 rbx=99aabbccddeeff00 x3=q:0123456789abcdef,fedcba9876543210 mx=5fbf => fcw=037f fsw=0 ftw=ffff f=*
@ mov [rdi], rax; fninit; mov rbx, [rdi]
  488907 dbe3 488b1f
  SDM 2A FINIT/FNINIT
fninit_touches_no_memory: rdi=D rax=1122334455667788 m0=0000000000000000 => rbx=1122334455667788 m0=8877665544332211 fcw=037f fsw=0 ftw=ffff f=*
@ fninit; add al, bl
  dbe3 00d8
  SDM 2A FINIT/FNINIT; 2A ADD
fninit_then_integer_code_runs_on: rax=7f rbx=1 => rax=80 fcw=037f fsw=0 ftw=ffff f=cpAzSO
@ add al, bl
  00d8
  SDM 2A ADD (no x87 state is named)
integer_code_keeps_the_x87_words: rax=7f rbx=1 fcw=1a2b fsw=3c4d ftw=5e6f => rax=80 f=cpAzSO
";

const MEMORY_FAULTS: &str = r"
@ mov r8d, 1; add al, bl; mov rcx, [rsi]; mov r9d, 2
  41b801000000 00d8 !488b0e 41b902000000
  SDM 3A 7.5; 3A 7.15 Interrupt 14
load_unmapped_is_precise: rsi=U rax=7f rbx=1 => r8=1 rax=80 f=cpAzSO ! PFR U
@ mov [rdi], rax
  !488907
  SDM 3A 7.15 Interrupt 14
store_unmapped: rdi=U => ! PFW U
store_readonly_page: rdi=R+8 => ! PFW R+8
@ add [rdi], rax
  !480107
  SDM 3A 7.5
rmw_readonly_page_keeps_flags: rdi=R+8 rax=1 => ! PFW R+8
@ inc dword ptr [rdi]
  !ff07
  SDM 3A 7.5
inc_readonly_page_keeps_flags: rdi=R => ! PFW R
@ xchg [rdi], rax
  !488707
  SDM 3A 7.5
xchg_readonly_page_keeps_register: rdi=R rax=5 => ! PFW R
@ cmpxchg [rdi], rcx
  !480fb10f
  SDM 2A CMPXCHG
cmpxchg_mismatch_still_writes: rdi=R rax=0102030405060709 rcx=1 => ! PFW R
@ xadd [rdi], rcx
  !480fc10f
  SDM 3A 7.5
xadd_readonly_page_keeps_register: rdi=R rcx=1 => ! PFW R
@ setz byte ptr [rdi]
  !0f9407
  SDM 3A 7.5
setcc_unmapped: rdi=U => ! PFW U
@ push rax
  !50
  SDM 3A 7.5
push_unmapped_keeps_rsp: rsp=U+8 => ! PFW U
@ pop rax
  !58
  SDM 3A 7.5
pop_unmapped_keeps_rsp: rsp=U => ! PFR U
@ pushfq
  !9c
  SDM 3A 7.5
pushfq_unmapped_keeps_rsp: rsp=U+8 => ! PFW U
@ popfq
  !9d
  SDM 3A 7.5
popfq_unmapped_keeps_rsp: rsp=U => ! PFR U
@ pop qword ptr [rdi]
  !8f07
  SDM 3A 7.5; 2B POP
pop_to_readonly_keeps_rsp: rsp=D rdi=R => ! PFW R
@ push qword ptr [rsi]
  !ff36
  SDM 3A 7.5
push_from_unmapped_keeps_rsp: rsi=U => ! PFR U
@ call 1f; 1: mov eax, 1
  !e800000000 b801000000
  SDM 3A 7.5; 2A CALL
call_unmapped_stack_keeps_rip: rsp=U+8 => ! PFW U
@ ret
  !c3
  SDM 3A 7.5; 2B RET
ret_unmapped_stack_keeps_rip: rsp=U => ! PFR U
@ cmovz rax, [rsi]
  !480f4406
  SDM 2A CMOVcc
cmov_false_still_reads_memory: rsi=U f= => ! PFR U
@ shl qword ptr [rdi], cl
  48d327
  SDM 2B SAL/SHL (read-modify-write of DEST)
shift_zero_count_leaves_memory_and_flags: rdi=D rcx=40 m0=0102030405060708 => f=*
@ shl qword ptr [rdi], cl
  !48d327
  SDM 2B SAL/SHL (tempDEST := DEST for every count; #PF)
shift_zero_count_still_reads_memory: rdi=U rcx=40 => ! PFR U
@ mul qword ptr [rsi]
  !48f726
  SDM 3A 7.5
mul_unmapped_keeps_rax_rdx: rsi=U => ! PFR U
@ movaps xmm0, [rsi+1]
  !0f284601
  SDM 2B MOVAPS; 1 11.6 / 2A 2.4 (exception type 1)
movaps_load_unaligned_is_gp: rsi=D => ! GP
@ movaps [rdi+8], xmm0
  !0f294708
  SDM 2B MOVAPS
movaps_store_unaligned_is_gp: rdi=D => ! GP
@ movdqa xmm1, [rsi+4]
  !660f6f4e04
  SDM 2B MOVDQA
movdqa_load_unaligned_is_gp: rsi=D => ! GP
@ movntdq [rdi+8], xmm0
  !660fe74708
  SDM 2B MOVNTDQ
movntdq_unaligned_is_gp: rdi=D => ! GP
@ paddd xmm0, [rsi+8]
  !660ffe4608
  SDM 2B PADDD; 2A 2.4 (type 4)
paddd_memory_unaligned_is_gp: rsi=D => ! GP
@ addps xmm0, [rsi+8]
  !0f584608
  SDM 2A ADDPS; 2A 2.4 (type 2)
addps_memory_unaligned_is_gp: rsi=D => ! GP
@ addss xmm0, [rsi+1]
  f30f584601
  SDM 2A ADDSS; 2A 2.4 (type 3)
addss_memory_unaligned_is_allowed: rsi=D x0=s:3f800000 m0=000000803f => x0=s:40000000 f=*
@ lock cmpxchg16b [rdi+8]
  !f0480fc74f08
  SDM 2A CMPXCHG16B
cmpxchg16b_unaligned_is_gp: rdi=D => ! GP
@ movss [rdi], xmm0
  !f30f1107
  SDM 3A 7.5
movss_store_readonly: rdi=R+c => ! PFW R+c
@ cld; rep movsb
  fc !f3a4
  SDM 2B REP; 3A 7.5
rep_movsb_fault_stops_at_failing_iteration: rsi=D rdi=U-4 rcx=10 m0=0102030405060708 => rsi=D+4 rdi=U rcx=c m1ffc=01020304 f=* ! PFW U
@ cld; rep stosq
  fc !f348ab
  SDM 2B REP; 3A 7.5
rep_stosq_fault_stops_at_failing_iteration: rdi=U-10 rcx=5 rax=1122334455667788 => rdi=U rcx=3 m1ff0=88776655443322118877665544332211 f=* ! PFW U
@ cld; rep lodsb
  fc !f3ac
  SDM 2B REP; 3A 7.5
rep_lodsb_source_fault: rsi=U-2 rcx=8 rax=0 m1ffe=aabb => rsi=U rcx=6 rax=bb f=* ! PFR U
@ cld; repe cmpsb
  fc !f3a6
  SDM 2B REPE (EFLAGS restored on a fault)
repe_cmpsb_fault_restores_flags: rsi=D rdi=U-2 rcx=8 m0=0102 m1ffe=0102 => rsi=D+2 rdi=U rcx=6 f=* ! PFR U
@ bt qword ptr [rsi], rax
  !480fa306
  SDM 2A BT
bt_memory_register_offset_can_fault: rsi=U-8 rax=40 f= => ! PFR U
@ mov eax, 1; jmp rbx
  b801000000 ffe3
  SDM 3A 7.15 Interrupt 14
jump_to_unmapped_faults_at_target: rbx=U => rax=1 rip=U f=* ! PFX U
@ jmp rbx
  ffe3
  SDM 3A 5.6 (XD); 3A 7.15 Interrupt 14
jump_to_data_page_faults_at_target: rbx=D+40 => rip=D+40 f=* ! PFX D+40
";

const STRADDLING_FAULT_ADDRESS: &str = r"
@ mov rcx, [rsi-4]
  !488b4efc
  SDM 3A 5.7 (the address with no translation); 3A 7.15 Interrupt 14
load_crossing_into_unmapped_page: rsi=U => ! PFR U
@ mov [rdi-4], rax
  !488947fc
  SDM 3A 5.7 (the address with no translation); 3A 7.5
store8_crossing_into_unmapped_page_writes_nothing: rdi=U rax=1122334455667788 => ! PFW U
@ movups xmm0, [rsi-8]
  !0f1046f8
  SDM 3A 5.7 (the address with no translation); 3A 7.5
movups_load_crossing_into_unmapped: rsi=U => ! PFR U
";

const NONCANONICAL_ADDRESS: &str = r"
@ movzx eax, byte ptr [rsi]
  !0fb606
  SDM 1 3.3.7.1; 2A MOVZX
noncanonical_byte_load_faults: rsi=0000800000000000 => ! GP
@ mov ax, [rsi]
  !668b06
  SDM 1 3.3.7.1; 2A MOV
noncanonical_word_load_faults: rsi=0000800000000000 => ! GP
@ mov eax, [rsi]
  !8b06
  SDM 1 3.3.7.1; 2A MOV
noncanonical_dword_load_faults: rsi=0000800000000000 => ! GP
@ mov rax, [rsi]
  !488b06
  SDM 1 3.3.7.1; 2A MOV
noncanonical_qword_load_faults: rsi=0000800000000000 => ! GP
@ mov byte ptr [rdi], al
  !8807
  SDM 1 3.3.7.1; 2A MOV
noncanonical_byte_store_faults: rdi=ffff7fffffffffff => ! GP
@ mov word ptr [rdi], ax
  !668907
  SDM 1 3.3.7.1; 2A MOV
noncanonical_word_store_faults: rdi=ffff7fffffffffff => ! GP
@ mov dword ptr [rdi], eax
  !8907
  SDM 1 3.3.7.1; 2A MOV
noncanonical_dword_store_faults: rdi=ffff7fffffffffff => ! GP
@ mov qword ptr [rdi], rax
  !488907
  SDM 1 3.3.7.1; 2A MOV
noncanonical_qword_store_faults: rdi=ffff7fffffffffff => ! GP
@ mov rax, [rsi]
  !488b06
  SDM 1 3.3.7.1; 2A MOV
qword_crossing_into_lower_hole_faults: rsi=00007fffffffffff => ! GP
qword_ending_at_last_lower_canonical_byte_is_unmapped: rsi=00007ffffffffff8 => ! PFR 00007ffffffffff8
@ movzx eax, byte ptr [rsi]
  !0fb606
  SDM 1 3.3.7.1; 2A MOVZX
last_lower_canonical_byte_is_unmapped: rsi=00007fffffffffff => ! PFR 00007fffffffffff
first_upper_canonical_byte_is_unmapped: rsi=ffff800000000000 => ! PFR ffff800000000000
@ movups xmm0, [rsi]
  !0f1006
  SDM 1 3.3.7.1; 2B MOVUPS
noncanonical_vector_load_faults: rsi=0000800000000000 => ! GP
vector_crossing_into_lower_hole_faults: rsi=00007fffffffffff => ! GP
vector_ending_at_last_lower_canonical_byte_is_unmapped: rsi=00007ffffffffff0 => ! PFR 00007ffffffffff0
@ movups [rdi], xmm0
  !0f1107
  SDM 1 3.3.7.1; 2B MOVUPS
noncanonical_vector_store_faults: rdi=ffff7fffffffffff => ! GP
vector_store_at_first_upper_canonical_byte_is_unmapped: rdi=ffff800000000000 => ! PFR ffff800000000000
@ movdqu xmm0, [rsi]
  !f30f6f06
  SDM 1 3.3.7.1; 2B MOVDQU
movdqu_crossing_into_lower_hole_faults: rsi=00007fffffffffff => ! GP
movdqu_at_first_upper_canonical_byte_is_unmapped: rsi=ffff800000000000 => ! PFR ffff800000000000
@ movdqu [rdi], xmm0
  !f30f7f07
  SDM 1 3.3.7.1; 2B MOVDQU
movdqu_store_crossing_into_lower_hole_faults: rdi=00007fffffffffff => ! GP
@ mov rax, gs:[rsi]
  !65488b06
  SDM 1 3.3.7.1, 3A 4.2; 2A MOV
wrapped_segment_address_is_checked: gsbase=0000800000000000 rsi=ffffffffffffffff => ! GP
noncanonical_segment_base_faults: gsbase=0000800000000000 rsi=0 => ! GP
canonical_upper_segment_base_is_unmapped: gsbase=ffff800000000000 rsi=0 => ! PFR ffff800000000000
";

