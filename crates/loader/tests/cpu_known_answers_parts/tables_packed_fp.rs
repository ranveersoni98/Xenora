const PACKED_INTEGER_SSE2: &str = r"
@ paddb xmm1, xmm2
  660ffcca
  SDM 2B PADDB
paddb_wraps: x1=b:ff,80,7f,00,01,fe,55,aa,ff,80,7f,00,01,fe,55,aa x2=b:01,80,01,00,ff,03,55,56,02,81,7f,ff,fe,ff,ab,aa => x1=b:00,00,80,00,00,01,aa,00,01,01,fe,ff,ff,fd,00,54 f=*
@ paddw xmm1, xmm2
  660ffdca
  SDM 2B PADDW
paddw_wraps: x1=w:ffff,8000,7fff,00ff,1234,0,fffe,8001 x2=w:1,8000,1,1,edcc,0,3,7fff => x1=w:0,0,8000,100,0,0,1,0 f=*
@ paddd xmm8, xmm15
  66450ffec7
  SDM 2B PADDD
paddd_no_cross_lane_carry: x8=d:ffffffff,7fffffff,80000000,0 x15=d:1,1,80000000,ffffffff => x8=d:0,80000000,0,ffffffff f=*
@ paddq xmm1, xmm2
  660fd4ca
  SDM 2B PADDQ
paddq_carries_within_quadword: x1=q:ffffffff,ffffffffffffffff x2=q:1,1 => x1=q:100000000,0 f=*
@ psubb xmm1, xmm2
  660ff8ca
  SDM 2B PSUBB
psubb_wraps: x1=b:00,80,7f,00,01,fe,55,aa,0,0,0,0,0,0,0,0 x2=b:01,01,ff,80,01,ff,56,aa,ff,80,7f,01,0,10,f0,aa => x1=b:ff,7f,80,80,00,ff,ff,00,01,80,81,ff,00,f0,10,56 f=*
@ psubw xmm1, xmm2; psubd xmm3, xmm4; psubq xmm5, xmm6
  660ff9ca 660ffadc 660ffbee
  SDM 2B PSUBW/PSUBD; 2B PSUBQ
psubw_psubd_psubq: x1=w:0,8000,7fff,1,ffff,0,0,5 x2=w:1,1,ffff,1,ffff,8000,ffff,3 x3=d:0,80000000,1,5 x4=d:1,1,ffffffff,5 x5=q:0,8000000000000000 x6=q:1,1 => x1=w:ffff,7fff,8000,0,0,8000,1,2 x3=d:ffffffff,7fffffff,2,0 x5=q:ffffffffffffffff,7fffffffffffffff f=*
@ paddsb xmm1, xmm2
  660fecca
  SDM 2B PADDSB
paddsb_saturates: x1=b:7f,80,7f,80,40,c0,01,ff,0,7f,80,70,90,10,f0,64 x2=b:01,ff,7f,80,40,c0,fe,ff,0,ff,01,10,f0,70,90,c8 => x1=b:7f,80,7f,80,7f,80,ff,fe,0,7e,81,7f,80,7f,80,2c f=*
@ paddsw xmm1, xmm2
  660fedca
  SDM 2B PADDSW
paddsw_saturates: x1=w:7fff,8000,7fff,8000,4000,c000,1,ffff x2=w:1,ffff,8000,8000,4000,c000,fffe,ffff => x1=w:7fff,8000,ffff,8000,7fff,8000,ffff,fffe f=*
@ paddusb xmm1, xmm2
  660fdcca
  SDM 2B PADDUSB
paddusb_saturates: x1=b:ff,80,7f,00,01,fe,55,aa,0,0,0,0,0,0,0,0 x2=b:01,80,80,00,ff,01,ab,55,ff,80,7f,0,0,0,0,1 => x1=b:ff,ff,ff,00,ff,ff,ff,ff,ff,80,7f,0,0,0,0,1 f=*
@ paddusw xmm1, xmm2; psubusw xmm3, xmm4
  660fddca 660fd9dc
  SDM 2B PADDUSW; 2B PSUBUSW
paddusw_psubusw_saturate: x1=w:ffff,8000,7fff,1,0,fffe,1234,8001 x2=w:1,8000,8000,1,0,1,1,7fff x3=w:0,1,8000,7fff,ffff,5,1234,0 x4=w:1,1,7fff,8000,1,5,ffff,ffff => x1=w:ffff,ffff,ffff,2,0,ffff,1235,ffff x3=w:0,0,1,0,fffe,0,0,0 f=*
@ psubsb xmm1, xmm2
  660fe8ca
  SDM 2B PSUBSB
psubsb_saturates: x1=b:80,7f,80,7f,00,00,ff,01,0,0,0,0,0,0,0,0 x2=b:01,ff,7f,80,80,7f,ff,01,80,7f,01,ff,0,0,0,0 => x1=b:80,7f,80,7f,7f,81,00,00,7f,81,ff,01,0,0,0,0 f=*
@ psubsw xmm1, xmm2
  660fe9ca
  SDM 2B PSUBSW
psubsw_saturates: x1=w:8000,7fff,0,0,ffff,8000,7fff,1234 x2=w:1,ffff,8000,7fff,ffff,8000,7fff,0234 => x1=w:8000,7fff,7fff,8001,0,0,0,1000 f=*
@ psubusb xmm1, xmm2
  660fd8ca
  SDM 2B PSUBUSB
psubusb_saturates: x1=b:00,01,ff,80,7f,10,20,30,0,0,0,0,ff,ff,ff,ff x2=b:01,01,01,7f,80,0f,21,30,0,1,ff,80,0,1,ff,80 => x1=b:00,00,fe,01,00,01,00,00,0,0,0,0,ff,fe,00,7f f=*
@ pmullw xmm1, xmm2
  660fd5ca
  SDM 2B PMULLW
pmullw_low_half: x1=w:8000,ffff,7fff,100,ffff,1234,8000,3 x2=w:8000,ffff,7fff,100,2,0,2,5 => x1=w:0,1,1,0,fffe,0,0,f f=*
@ pmulhw xmm1, xmm2
  660fe5ca
  SDM 2B PMULHW
pmulhw_signed_high_half: x1=w:8000,ffff,7fff,100,ffff,4000,8000,8000 x2=w:8000,ffff,7fff,100,2,4,7fff,1 => x1=w:4000,0,3fff,1,ffff,1,c000,ffff f=*
@ pmulhuw xmm1, xmm2
  660fe4ca
  SDM 2B PMULHUW
pmulhuw_unsigned_high_half: x1=w:8000,ffff,7fff,100,ffff,4000,8000,8000 x2=w:8000,ffff,7fff,100,2,4,7fff,1 => x1=w:4000,fffe,3fff,1,1,1,3fff,0 f=*
@ pmuludq xmm1, xmm2
  660ff4ca
  SDM 2B PMULUDQ
pmuludq_uses_even_dwords: x1=d:ffffffff,11111111,80000000,22222222 x2=d:ffffffff,33333333,2,44444444 => x1=q:fffffffe00000001,100000000 f=*
@ pmaddwd xmm1, xmm2
  660ff5ca
  SDM 2B PMADDWD
pmaddwd_all_minimums_wrap: x1=w:8000,8000,7fff,7fff,ffff,1,8000,0 x2=w:8000,8000,7fff,7fff,1,ffff,7fff,1234 => x1=d:80000000,7ffe0002,fffffffe,c0008000 f=*
@ psadbw xmm1, xmm2
  660ff6ca
  SDM 2B PSADBW
psadbw: x1=b:ff,0,ff,0,ff,0,ff,0,1,2,3,4,5,6,7,8 x2=b:0,ff,0,ff,0,ff,0,ff,8,7,6,5,4,3,2,1 => x1=q:7f8,20 f=*
@ pavgb xmm1, xmm2; pavgw xmm3, xmm4
  660fe0ca 660fe3dc
  SDM 2B PAVGB/PAVGW
pavgb_pavgw_round_up: x1=b:ff,ff,0,1,fe,80,7f,2,0,0,0,0,0,0,0,0 x2=b:ff,0,1,2,ff,81,80,2,0,0,0,0,0,0,0,1 x3=w:ffff,ffff,0,1,fffe,8000,7fff,2 x4=w:ffff,0,1,2,ffff,8001,8000,2 => x1=b:ff,80,1,2,ff,81,80,2,0,0,0,0,0,0,0,1 x3=w:ffff,8000,1,2,ffff,8001,8000,2 f=*
@ movdqa xmm3, xmm1; pminub xmm1, xmm2; pmaxub xmm3, xmm2; movdqa xmm6, xmm4; pminsw xmm4, xmm5; pmaxsw xmm6, xmm5
  660f6fd9 660fdaca 660fdeda 660f6ff4 660feae5 660feef5
  SDM 2B PMINUB; 2B PMAXUB; 2B PMINSW; 2B PMAXSW
pmin_pmax_ub_sw: x1=b:80,7f,ff,0,1,fe,0,0,0,0,0,0,0,0,0,0 x2=b:7f,80,0,ff,1,ff,0,0,0,0,0,0,0,0,0,1 x4=w:8000,7fff,ffff,0,1,0,0,0 x5=w:7fff,8000,0,ffff,1,0,0,0 => x1=b:7f,7f,0,0,1,fe,0,0,0,0,0,0,0,0,0,0 x3=b:80,80,ff,ff,1,ff,0,0,0,0,0,0,0,0,0,1 x4=w:8000,8000,ffff,ffff,1,0,0,0 x6=w:7fff,7fff,0,0,1,0,0,0 f=*
@ pcmpeqb xmm1, xmm2; pcmpeqw xmm3, xmm4; pcmpeqd xmm5, xmm6
  660f74ca 660f75dc 660f76ee
  SDM 2B PCMPEQB/W/D
pcmpeqb_w_d: x1=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x2=b:0,0,2,0,4,0,6,0,8,0,a,0,c,0,e,0 x3=w:1,100,ffff,0,8000,7fff,5,6 x4=w:1,1,ffff,0,8000,8000,5,7 x5=d:1,2,80000000,ffffffff x6=d:1,3,80000000,7fffffff => x1=b:ff,0,ff,0,ff,0,ff,0,ff,0,ff,0,ff,0,ff,0 x3=w:ffff,0,ffff,ffff,ffff,0,ffff,0 x5=d:ffffffff,0,ffffffff,0 f=*
@ pcmpgtb xmm1, xmm2; pcmpgtw xmm3, xmm4; pcmpgtd xmm5, xmm6
  660f64ca 660f65dc 660f66ee
  SDM 2B PCMPGTB/W/D
pcmpgt_is_signed: x1=b:7f,80,0,ff,1,0,5,fb,0,0,0,0,0,0,0,0 x2=b:80,7f,ff,0,0,1,5,fa,0,0,0,0,0,0,0,0 x3=w:7fff,8000,0,ffff,1,0,5,0 x4=w:8000,7fff,ffff,0,0,1,5,0 x5=d:7fffffff,80000000,0,1 x6=d:80000000,7fffffff,ffffffff,1 => x1=b:ff,0,ff,0,ff,0,0,ff,0,0,0,0,0,0,0,0 x3=w:ffff,0,ffff,0,ffff,0,0,0 x5=d:ffffffff,0,ffffffff,0 f=*
@ pandn xmm1, xmm2
  660fdfca
  SDM 2B PANDN
pandn_inverts_first_operand: x1=q:ffff0000ffff0000,0 x2=q:ff00ff00ff00ff00,0123456789abcdef => x1=q:0000ff000000ff00,0123456789abcdef f=*
@ pand xmm1, xmm2; por xmm3, xmm2; pxor xmm4, xmm2; pxor xmm5, xmm5
  660fdbca 660febda 660fefe2 660fefed
  SDM 2B PAND; 2B POR; 2B PXOR
pand_por_pxor: x1=q:ffff0000ffff0000,f x2=q:ff00ff00ff00ff00,3 x3=q:00ff000000ff0000,4 x4=q:ffffffffffffffff,3 => x1=q:ff000000ff000000,3 x3=q:ffffff00ffffff00,7 x4=q:00ff00ff00ff00ff,0 x5=q:0,0 f=*
@ psllw xmm1, 15; psllw xmm2, 16; psllw xmm3, 0
  660f71f10f 660f71f210 660f71f300
  SDM 2B PSLLW
psllw_imm_15_and_16: x1=w:1,2,3,ffff,8000,0,5,6 x2=w:1,2,3,ffff,8000,0,5,6 x3=w:1,2,3,4,5,6,7,8 => x1=w:8000,0,8000,8000,0,0,8000,0 x2=w:0,0,0,0,0,0,0,0 x3=w:1,2,3,4,5,6,7,8 f=*
@ pslld xmm1, 31; pslld xmm2, 32; psllq xmm3, 63; psllq xmm4, 64; psllq xmm5, 255
  660f72f11f 660f72f220 660f73f33f 660f73f440 660f73f5ff
  SDM 2B PSLLD; 2B PSLLQ
pslld_psllq_boundary: x1=d:1,2,3,ffffffff x2=d:1,2,3,ffffffff x3=q:1,2 x4=q:1,ffffffffffffffff x5=q:1,ffffffffffffffff => x1=d:80000000,0,80000000,80000000 x2=q:0,0 x3=q:8000000000000000,0 x4=q:0,0 x5=q:0,0 f=*
@ psllw xmm1, xmm7; pslld xmm2, xmm7; psllq xmm3, xmm7
  660ff1cf 660ff2d7 660ff3df
  SDM 2B PSLLW/PSLLD/PSLLQ
psll_register_count_uses_all_low_64_bits: x1=w:1,2,3,4,5,6,7,8 x2=d:1,2,3,4 x3=q:1,2 x7=q:100000001,0 => x1=q:0,0 x2=q:0,0 x3=q:0,0 f=*
psll_register_count_ignores_high_64_bits: x1=w:1,2,3,4,5,6,7,8 x2=d:1,2,3,4 x3=q:1,8000000000000000 x7=q:1,ffffffffffffffff => x1=w:2,4,6,8,a,c,e,10 x2=d:2,4,6,8 x3=q:2,0 f=*
@ psrlw xmm1, 15; psrlw xmm2, 16; psrld xmm3, 31; psrld xmm4, 32; psrlq xmm5, 63; psrlq xmm6, 64
  660f71d10f 660f71d210 660f72d31f 660f72d420 660f73d53f 660f73d640
  SDM 2B PSRLW/PSRLD/PSRLQ
psrl_boundary: x1=w:8000,7fff,ffff,0,1,c000,0,ffff x2=q:ffffffffffffffff,ffffffffffffffff x3=d:80000000,7fffffff,ffffffff,1 x4=q:ffffffffffffffff,ffffffffffffffff x5=q:8000000000000000,7fffffffffffffff x6=q:ffffffffffffffff,1 => x1=w:1,0,1,0,0,1,0,1 x2=q:0,0 x3=d:1,0,1,0 x4=q:0,0 x5=q:1,0 x6=q:0,0 f=*
@ psraw xmm1, 16; psraw xmm2, 255; psrad xmm3, 32; psrad xmm4, xmm7
  660f71e110 660f71e2ff 660f72e320 660fe2e7
  SDM 2B PSRAW/PSRAD
psraw_psrad_fill_with_sign_past_width: x1=w:8000,7fff,ffff,1,c000,0,fffe,4000 x2=w:8000,7fff,ffff,1,c000,0,fffe,4000 x3=d:80000000,7fffffff,ffffffff,1 x4=d:80000000,7fffffff,c0000000,1 x7=q:8000000000000000,0 => x1=w:ffff,0,ffff,0,ffff,0,ffff,0 x2=w:ffff,0,ffff,0,ffff,0,ffff,0 x3=d:ffffffff,0,ffffffff,0 x4=d:ffffffff,0,ffffffff,0 f=*
@ psraw xmm1, 15; psrad xmm2, 1
  660f71e10f 660f72e201
  SDM 2B PSRAW/PSRAD
psraw_by_15_and_1: x1=w:8000,7fff,ffff,1,c000,0,fffe,4000 x2=d:80000001,7fffffff,ffffffff,1 => x1=w:ffff,0,ffff,0,ffff,0,ffff,0 x2=d:c0000000,3fffffff,ffffffff,0 f=*
@ pslldq xmm1, 1; pslldq xmm2, 15; pslldq xmm3, 16; psrldq xmm4, 1; psrldq xmm5, 15; psrldq xmm6, 255
  660f73f901 660f73fa0f 660f73fb10 660f73dc01 660f73dd0f 660f73deff
  SDM 2B PSLLDQ; 2B PSRLDQ
pslldq_psrldq_boundaries: x1=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 x2=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 x3=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 x4=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 x5=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 x6=b:1,2,3,4,5,6,7,8,9,a,b,c,d,e,f,10 => x1=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x2=b:0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1 x3=q:0,0 x4=b:2,3,4,5,6,7,8,9,a,b,c,d,e,f,10,0 x5=b:10,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0 x6=q:0,0 f=*
@ packsswb xmm1, xmm2
  660f63ca
  SDM 2B PACKSSWB
packsswb_saturates_signed: x1=w:7f,80,ff80,ff7f,0,7fff,8000,ffff x2=w:1,ffff,100,ff00,7e,81,ff81,fe7f => x1=b:7f,7f,80,80,0,7f,80,ff,1,ff,7f,80,7e,7f,81,80 f=*
@ packuswb xmm1, xmm2
  660f67ca
  SDM 2B PACKUSWB
packuswb_saturates_unsigned: x1=w:ff,100,ffff,8000,7fff,0,1,80 x2=w:fe,101,ff00,0,200,7f,81,ffff => x1=b:ff,ff,0,0,ff,0,1,80,fe,ff,0,0,ff,7f,81,0 f=*
@ packssdw xmm1, xmm1
  660f6bc9
  SDM 2B PACKSSDW
packssdw_same_register: x1=d:7fff,8000,ffff8000,ffff7fff => x1=w:7fff,7fff,8000,8000,7fff,7fff,8000,8000 f=*
@ movdqa xmm3, xmm1; punpcklbw xmm1, xmm2; punpckhbw xmm3, xmm2
  660f6fd9 660f60ca 660f68da
  SDM 2B PUNPCKLBW; 2B PUNPCKHBW
punpckl_h_bw: x1=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x2=b:10,11,12,13,14,15,16,17,18,19,1a,1b,1c,1d,1e,1f => x1=b:0,10,1,11,2,12,3,13,4,14,5,15,6,16,7,17 x3=b:8,18,9,19,a,1a,b,1b,c,1c,d,1d,e,1e,f,1f f=*
@ movdqa xmm3, xmm1; movdqa xmm4, xmm1; movdqa xmm5, xmm1; movdqa xmm6, xmm1; movdqa xmm7, xmm1; punpcklwd xmm1, xmm2; punpckhwd xmm3, xmm2; punpckldq xmm4, xmm2; punpckhdq xmm5, xmm2; punpcklqdq xmm6, xmm2; punpckhqdq xmm7, xmm2
  660f6fd9 660f6fe1 660f6fe9 660f6ff1 660f6ff9 660f61ca 660f69da 660f62e2 660f6aea 660f6cf2 660f6dfa
  SDM 2B PUNPCKL*; 2B PUNPCKH*
punpck_wd_dq_qdq: x1=w:0,1,2,3,4,5,6,7 x2=w:10,11,12,13,14,15,16,17 => x1=w:0,10,1,11,2,12,3,13 x3=w:4,14,5,15,6,16,7,17 x4=w:0,1,10,11,2,3,12,13 x5=w:4,5,14,15,6,7,16,17 x6=w:0,1,2,3,10,11,12,13 x7=w:4,5,6,7,14,15,16,17 f=*
@ pshufd xmm1, xmm2, 0x1b; pshuflw xmm3, xmm2, 0x93; pshufhw xmm4, xmm2, 0x39
  660f70ca1b f20f70da93 f30f70e239
  SDM 2B PSHUFD; 2B PSHUFLW; 2B PSHUFHW
pshufd_pshuflw_pshufhw: x2=w:0,1,2,3,4,5,6,7 => x1=w:6,7,4,5,2,3,0,1 x3=w:3,0,1,2,4,5,6,7 x4=w:0,1,2,3,5,6,7,4 f=*
@ shufps xmm1, xmm2, 0x1b; shufpd xmm3, xmm4, 1; shufps xmm5, xmm5, 0x4e
  0fc6ca1b 660fc6dc01 0fc6ed4e
  SDM 2B SHUFPS; 2B SHUFPD
shufps_shufpd: x1=d:a0,a1,a2,a3 x2=d:b0,b1,b2,b3 x3=q:1,2 x4=q:3,4 x5=d:c0,c1,c2,c3 => x1=d:a3,a2,b1,b0 x3=q:2,3 x5=d:c2,c3,c0,c1 f=*
@ movaps xmm3, xmm1; movaps xmm4, xmm1; movaps xmm5, xmm1; unpcklps xmm1, xmm2; unpckhps xmm3, xmm2; unpcklpd xmm4, xmm2; unpckhpd xmm5, xmm2
  0f28d9 0f28e1 0f28e9 0f14ca 0f15da 660f14e2 660f15ea
  SDM 2B UNPCK*
unpcklps_unpckhps_unpcklpd_unpckhpd: x1=d:a0,a1,a2,a3 x2=d:b0,b1,b2,b3 => x1=d:a0,b0,a1,b1 x3=d:a2,b2,a3,b3 x4=d:a0,a1,b0,b1 x5=d:a2,a3,b2,b3 f=*
@ pextrw eax, xmm1, 7; pextrw ecx, xmm1, 0x0a; pinsrw xmm2, ebx, 0x0b
  660fc5c107 660fc5c90a 660fc4d30b
  SDM 2B PEXTRW; 2B PINSRW
pextrw_pinsrw_index_mask: x1=w:0,1,f002,3,4,5,6,f007 x2=w:0,0,0,0,0,0,0,0 rax=ffffffffffffffff rcx=ffffffffffffffff rbx=ffff1234 => rax=f007 rcx=f002 x2=w:0,0,0,1234,0,0,0,0 f=*
@ pmovmskb eax, xmm1; movmskps ecx, xmm1; movmskpd edx, xmm1
  660fd7c1 0f50c9 660f50d1
  SDM 2B PMOVMSKB; 2B MOVMSKPS; 2B MOVMSKPD
pmovmskb_movmskps_movmskpd: x1=b:80,7f,0,ff,0,0,0,80,0,0,0,0,80,0,0,80 rax=ffffffffffffffff rcx=ffffffffffffffff rdx=ffffffffffffffff => rax=9089 rcx=b rdx=3 f=*
@ movd xmm1, eax; movq xmm2, rax; movd ecx, xmm3; movq rdx, xmm3; movq xmm4, xmm3
  660f6ec8 66480f6ed0 660f7ed9 66480f7eda f30f7ee3
  SDM 2B MOVD/MOVQ
movd_movq_zero_upper_bits: rax=1122334455667788 rcx=ffffffffffffffff x3=q:8877665544332211,5555555555555555 => x1=d:55667788,0,0,0 x2=q:1122334455667788,0 rcx=44332211 rdx=8877665544332211 x4=q:8877665544332211,0 f=*
@ movss xmm1, xmm2; movss xmm3, dword ptr [rsi]
  f30f10ca f30f101e
  SDM 2B MOVSS
movss_register_merges_memory_zeroes: x1=d:1,2,3,4 x2=d:5,6,7,8 x3=d:9,a,b,c rsi=D m0=44332211 => x1=d:5,2,3,4 x3=d:11223344,0,0,0 f=*
@ movsd xmm1, xmm2; movsd xmm3, qword ptr [rsi]
  f20f10ca f20f101e
  SDM 2B MOVSD
movsd_register_merges_memory_zeroes: x1=q:1,2 x2=q:3,4 x3=q:5,6 rsi=D m0=8877665544332211 => x1=q:3,2 x3=q:1122334455667788,0 f=*
@ movlps xmm1, [rsi]; movhps xmm2, [rsi]; movhlps xmm3, xmm4; movlhps xmm5, xmm4; movhps [rdi], xmm4
  0f120e 0f1616 0f12dc 0f16ec 0f1727
  SDM 2B MOVLPS; 2B MOVHPS; 2B MOVHLPS; 2B MOVLHPS
movlps_movhps_movhlps_movlhps: x1=q:1,2 x2=q:3,4 x3=q:5,6 x4=q:7,8 x5=q:9,a rsi=D rdi=D+8 m0=efcdab8967452301 m8=0000000000000000 => x1=q:0123456789abcdef,2 x2=q:3,0123456789abcdef x3=q:8,6 x5=q:9,7 m8=0800000000000000 f=*
@ movdqa [rdi], xmm1; movaps xmm2, [rdi]; movntdq [rdi+0x10], xmm1; movnti [rdi+0x20], rax
  660f7f0f 0f2817 660fe74f10 480fc34720
  SDM 2B MOVDQA; 2B MOVAPS
movdqa_movaps_aligned_store_and_load: x1=q:1122334455667788,99aabbccddeeff00 rdi=D rax=0102030405060708 m0=00 m10=00 m20=00 => x2=q:1122334455667788,99aabbccddeeff00 m0=887766554433221100ffeeddccbbaa99887766554433221100ffeeddccbbaa990807060504030201 f=*
@ maskmovdqu xmm1, xmm2
  660ff7ca
  SDM 2B MASKMOVDQU
maskmovdqu_selects_bytes: x1=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x2=b:80,7f,ff,0,80,0,0,0,0,0,0,0,0,0,0,81 rdi=D+1 m0=ffffffffffffffffffffffffffffffffffff => m0=ff00ff02ff04ffffffffffffffffffff0fff f=*
@ andnps xmm1, xmm2; xorps xmm3, xmm3; orps xmm4, xmm2; andpd xmm5, xmm2
  0f55ca 0f57db 0f56e2 660f54ea
  SDM 2A ANDNPS; 2B XORPS; 2B ORPS
andnps_xorps_orps: x1=q:ffffffff00000000,0 x2=q:123456789abcdef0,7 x4=q:8000000000000000,8 x5=q:ff,5 => x1=q:9abcdef0,7 x3=q:0,0 x4=q:923456789abcdef0,f x5=q:f0,5 f=*
@ paddd xmm9, xmmword ptr [r12+r13*4+0x10]
  66470ffe4cac10
  SDM 2B PADDD; 2A 2.2.1.2
paddd_memory_source_high_registers: x9=d:1,2,3,4 r12=D r13=4 m20=0a0000000b0000000c0000000d000000 => x9=d:b,d,f,11 f=*
@ movdqa [rdi], xmm1; movaps xmm2, [rdi]; movntdq [rdi+0x10], xmm1
  660f7f0f 0f2817 660fe74f10
  SDM 2B MOVDQA; 2B MOVAPS; 2B MOVNTDQ
movdqa_movaps_movntdq_round_trip: x1=q:1122334455667788,99aabbccddeeff00 rdi=D m0=00 => x2=q:1122334455667788,99aabbccddeeff00 m0=887766554433221100ffeeddccbbaa99887766554433221100ffeeddccbbaa99 f=*
";

const PACKED_INTEGER_BEYOND_SSE2: &str = r"
@ pshufb xmm1, xmm2
  660f3800ca
  SDM 2B PSHUFB
pshufb: x1=b:10,11,12,13,14,15,16,17,18,19,1a,1b,1c,1d,1e,1f x2=b:f,e,80,0,ff,1,10,1f,7f,81,2,3,4,5,6,7 => x1=b:1f,1e,0,10,0,11,10,1f,1f,0,12,13,14,15,16,17 f=*
@ palignr xmm1, xmm2, 5; palignr xmm3, xmm2, 17; palignr xmm4, xmm2, 32
  660f3a0fca05 660f3a0fda11 660f3a0fe220
  SDM 2B PALIGNR
palignr: x1=b:10,11,12,13,14,15,16,17,18,19,1a,1b,1c,1d,1e,1f x2=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x3=b:10,11,12,13,14,15,16,17,18,19,1a,1b,1c,1d,1e,1f => x1=b:5,6,7,8,9,a,b,c,d,e,f,10,11,12,13,14 x3=b:11,12,13,14,15,16,17,18,19,1a,1b,1c,1d,1e,1f,0 x4=q:0,0 f=*
@ pabsb xmm1, xmm2; pabsw xmm3, xmm4; pabsd xmm5, xmm6
  660f381cca 660f381ddc 660f381eee
  SDM 2B PABSB/PABSW/PABSD
pabs_min_is_unchanged: x2=b:80,81,7f,ff,0,1,fe,c0,0,0,0,0,0,0,0,0 x4=w:8000,8001,7fff,ffff,0,1,fffe,c000 x6=d:80000000,ffffffff,7fffffff,0 => x1=b:80,7f,7f,1,0,1,2,40,0,0,0,0,0,0,0,0 x3=w:8000,7fff,7fff,1,0,1,2,4000 x5=d:80000000,1,7fffffff,0 f=*
@ phaddw xmm1, xmm2; phaddd xmm3, xmm4; phsubw xmm5, xmm6
  660f3801ca 660f3802dc 660f3805ee
  SDM 2B PHADDW/PHADDD; 2B PHSUBW
phaddw_phaddd_phsubw: x1=w:1,2,7fff,1,ffff,1,8000,8000 x2=w:3,4,5,6,7,8,9,a x3=d:ffffffff,1,7fffffff,1 x4=d:2,3,4,5 x5=w:1,2,8000,1,5,5,0,ffff x6=w:9,1,0,0,0,1,1,0 => x1=w:3,8000,0,0,7,b,f,13 x3=d:0,80000000,5,9 x5=w:ffff,7fff,0,1,8,0,ffff,1 f=*
@ phaddsw xmm1, xmm2; pmaddubsw xmm3, xmm4
  660f3803ca 660f3804dc
  SDM 2B PHADDSW; 2B PMADDUBSW
phaddsw_pmaddubsw_saturate: x1=w:7fff,1,8000,ffff,1,2,0,0 x2=w:4000,4000,c000,bfff,5,6,ffff,ffff x3=b:ff,ff,ff,ff,1,2,80,80,0,0,0,0,0,0,0,0 x4=b:7f,7f,80,80,ff,3,1,ff,0,0,0,0,0,0,0,0 => x1=w:7fff,8000,3,0,7fff,8000,b,fffe x3=w:7fff,8000,5,0,0,0,0,0 f=*
@ pmulhrsw xmm1, xmm2
  660f380bca
  SDM 2B PMULHRSW
pmulhrsw: x1=w:8000,7fff,4000,1,ffff,8000,0,4000 x2=w:8000,7fff,4000,4000,4000,7fff,0,1 => x1=w:8000,7ffe,2000,1,0,8001,0,1 f=*
@ psignb xmm1, xmm2; psignw xmm3, xmm4; psignd xmm5, xmm6
  660f3808ca 660f3809dc 660f380aee
  SDM 2B PSIGNB/PSIGNW/PSIGND
psign: x1=b:80,7f,1,5,0,0,0,0,0,0,0,0,0,0,0,0 x2=b:ff,80,0,1,ff,0,1,0,0,0,0,0,0,0,0,0 x3=w:8000,7fff,1,5,0,0,0,0 x4=w:ffff,8000,0,1,ffff,0,1,0 x5=d:80000000,5,5,5 x6=d:ffffffff,0,80000000,1 => x1=b:80,81,0,5,0,0,0,0,0,0,0,0,0,0,0,0 x3=w:8000,8001,0,5,0,0,0,0 x5=d:80000000,0,fffffffb,5 f=*
@ pmulld xmm1, xmm2; pmuldq xmm3, xmm4
  660f3840ca 660f3828dc
  SDM 2B PMULLD; 2B PMULDQ
pmulld_pmuldq: x1=d:ffffffff,80000000,10000,7fffffff x2=d:ffffffff,2,10000,2 x3=d:ffffffff,11111111,80000000,0 x4=d:2,22222222,80000000,0 => x1=d:1,0,0,fffffffe x3=q:fffffffffffffffe,4000000000000000 f=*
@ pminsb xmm1, xmm0; pmaxsb xmm2, xmm0; pminuw xmm3, xmm0; pmaxuw xmm4, xmm0; pminsd xmm5, xmm0; pmaxud xmm6, xmm0
  660f3838c8 660f383cd0 660f383ad8 660f383ee0 660f3839e8 660f383ff0
  SDM 2B PMINSB; 2B PMAXSB; 2B PMINUW; 2B PMAXUW; 2B PMINSD; 2B PMAXUD
pmin_pmax_sse41: x0=d:80000000,7fffffff,0,ffffffff x1=q:0,0 x2=q:0,0 x3=q:1000100010001000,1000100010001000 x4=q:1000100010001000,1000100010001000 x5=d:0,0,0,0 x6=d:1,1,1,1 => x1=b:0,0,0,80,ff,ff,ff,0,0,0,0,0,ff,ff,ff,ff x2=b:0,0,0,0,0,0,0,7f,0,0,0,0,0,0,0,0 x3=w:0,1000,1000,1000,0,0,1000,1000 x4=w:1000,8000,ffff,7fff,1000,1000,ffff,ffff x5=d:80000000,0,0,ffffffff x6=d:80000000,7fffffff,1,ffffffff f=*
@ packusdw xmm1, xmm2
  660f382bca
  SDM 2B PACKUSDW
packusdw: x1=d:ffff,10000,ffffffff,0 x2=d:80000000,7fffffff,1,8000 => x1=w:ffff,ffff,0,0,0,ffff,1,8000 f=*
@ pcmpeqq xmm1, xmm2; pcmpgtq xmm3, xmm4
  660f3829ca 660f3837dc
  SDM 2B PCMPEQQ; 2B PCMPGTQ
pcmpeqq_pcmpgtq: x1=q:1,ffffffff00000000 x2=q:1,ffffffff00000001 x3=q:7fffffffffffffff,8000000000000000 x4=q:8000000000000000,7fffffffffffffff => x1=q:ffffffffffffffff,0 x3=q:ffffffffffffffff,0 f=*
@ pmovsxbw xmm1, xmm0; pmovzxbd xmm2, xmm0; pmovsxwq xmm3, xmm0; pmovzxdq xmm4, xmm0; pmovsxdq xmm5, xmm0
  660f3820c8 660f3831d0 660f3824d8 660f3835e0 660f3825e8
  SDM 2B PMOVSX; 2B PMOVZX
pmovsx_pmovzx: x0=b:80,7f,ff,1,0,80,ff,ff,0,0,0,0,0,0,0,0 => x1=w:ff80,7f,ffff,1,0,ff80,ffff,ffff x2=d:80,7f,ff,1 x3=q:7f80,1ff x4=q:01ff7f80,ffff8000 x5=q:01ff7f80,ffffffffffff8000 f=*
@ pextrb eax, xmm1, 0x1f; pextrd ecx, xmm1, 2; pextrq rdx, xmm1, 1; pinsrb xmm2, ebx, 3; pinsrd xmm3, ebx, 1; pinsrq xmm4, rbx, 1
  660f3a14c81f 660f3a16c902 66480f3a16ca01 660f3a20d303 660f3a22db01 66480f3a22e301
  SDM 2B PEXTRB/PEXTRD/PEXTRQ; 2B PINSRB/PINSRD/PINSRQ
pextr_pinsr_sse41: x1=q:1,f123456789abcdef x2=q:0,0 x3=q:0,0 x4=q:0,0 rbx=1122334455667788 rax=ffffffffffffffff rcx=ffffffffffffffff => rax=f1 rcx=89abcdef rdx=f123456789abcdef x2=q:88000000,0 x3=q:5566778800000000,0 x4=q:0,1122334455667788 f=*
@ ptest xmm1, xmm2
  660f3817ca
  SDM 2B PTEST
ptest_flags: x1=q:ff00,0 x2=q:00ff,0 => f=cpaZso
ptest_carry_when_source_is_subset: x1=q:ff0f,1 x2=q:0f0f,1 => f=Cpazso
@ pblendvb xmm1, xmm2
  660f3810ca
  SDM 2B PBLENDVB
pblendvb_uses_xmm0_msb: x0=b:80,0,ff,7f,0,0,0,0,0,0,0,0,0,0,0,80 x1=b:1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1 x2=b:2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2 => x1=b:2,1,2,1,1,1,1,1,1,1,1,1,1,1,1,2 f=*
@ pblendw xmm1, xmm2, 0x81; blendps xmm3, xmm2, 5
  660f3a0eca81 660f3a0cda05
  SDM 2B PBLENDW; 2A BLENDPS
pblendw_blendps: x1=w:0,0,0,0,0,0,0,0 x2=w:1,2,3,4,5,6,7,8 x3=d:0,0,0,0 => x1=w:1,0,0,0,0,0,0,8 x3=w:1,2,0,0,5,6,0,0 f=*
@ insertps xmm1, xmm2, 0x98
  660f3a21ca98
  SDM 2A INSERTPS
insertps_zero_mask: x1=d:1,2,3,4 x2=d:5,6,7,8 => x1=d:1,7,3,0 f=*
@ phminposuw xmm1, xmm2
  660f3841ca
  SDM 2B PHMINPOSUW
phminposuw: x2=w:5,3,ffff,3,9,8,7,6 => x1=w:3,1,0,0,0,0,0,0 f=*
@ mpsadbw xmm1, xmm2, 5
  660f3a42ca05
  SDM 2B MPSADBW
mpsadbw: x1=b:0,1,2,3,4,5,6,7,8,9,a,b,c,d,e,f x2=b:0,0,0,0,4,5,6,7,0,0,0,0,0,0,0,0 => x1=w:0,4,8,c,10,14,18,1c f=*
";

const FP_ROUNDING: &str = r"
@ addss xmm1, xmm2
  f30f58ca
  SDM 2A ADDSS; 1 4.8.4 Table 4-9
addss_tie_nearest: x1=s:3f800000 x2=s:33800000 mx=1f80 => x1=s:3f800000 mx=1fa0 f=*
addss_tie_down: x1=s:3f800000 x2=s:33800000 mx=3f80 => x1=s:3f800000 mx=3fa0 f=*
addss_tie_up: x1=s:3f800000 x2=s:33800000 mx=5f80 => x1=s:3f800001 mx=5fa0 f=*
addss_tie_zero: x1=s:3f800000 x2=s:33800000 mx=7f80 => x1=s:3f800000 mx=7fa0 f=*
addss_tie_odd_nearest: x1=s:3f800001 x2=s:33800000 mx=1f80 => x1=s:3f800002 mx=1fa0 f=*
addss_tie_odd_down: x1=s:3f800001 x2=s:33800000 mx=3f80 => x1=s:3f800001 mx=3fa0 f=*
addss_tie_odd_up: x1=s:3f800001 x2=s:33800000 mx=5f80 => x1=s:3f800002 mx=5fa0 f=*
addss_tie_odd_zero: x1=s:3f800001 x2=s:33800000 mx=7f80 => x1=s:3f800001 mx=7fa0 f=*
@ subss xmm1, xmm2
  f30f5cca
  SDM 2B SUBSS; 1 4.8.4 Table 4-9
subss_negative_tie_nearest: x1=s:bf800000 x2=s:33800000 mx=1f80 => x1=s:bf800000 mx=1fa0 f=*
subss_negative_tie_down: x1=s:bf800000 x2=s:33800000 mx=3f80 => x1=s:bf800001 mx=3fa0 f=*
subss_negative_tie_up: x1=s:bf800000 x2=s:33800000 mx=5f80 => x1=s:bf800000 mx=5fa0 f=*
subss_negative_tie_zero: x1=s:bf800000 x2=s:33800000 mx=7f80 => x1=s:bf800000 mx=7fa0 f=*
@ divsd xmm1, xmm2
  f20f5eca
  SDM 2A DIVSD; 1 4.8.4 Table 4-9
divsd_one_third_nearest: x1=r:3ff0000000000000 x2=r:4008000000000000 mx=1f80 => x1=r:3fd5555555555555 mx=1fa0 f=*
divsd_one_third_down: x1=r:3ff0000000000000 x2=r:4008000000000000 mx=3f80 => x1=r:3fd5555555555555 mx=3fa0 f=*
divsd_one_third_up: x1=r:3ff0000000000000 x2=r:4008000000000000 mx=5f80 => x1=r:3fd5555555555556 mx=5fa0 f=*
divsd_one_third_zero: x1=r:3ff0000000000000 x2=r:4008000000000000 mx=7f80 => x1=r:3fd5555555555555 mx=7fa0 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 2A DIVSS; 1 4.8.4 Table 4-9
divss_one_third_nearest: x1=s:3f800000 x2=s:40400000 mx=1f80 => x1=s:3eaaaaab mx=1fa0 f=*
divss_one_third_down: x1=s:3f800000 x2=s:40400000 mx=3f80 => x1=s:3eaaaaaa mx=3fa0 f=*
divss_one_third_up: x1=s:3f800000 x2=s:40400000 mx=5f80 => x1=s:3eaaaaab mx=5fa0 f=*
divss_one_third_zero: x1=s:3f800000 x2=s:40400000 mx=7f80 => x1=s:3eaaaaaa mx=7fa0 f=*
@ divsd xmm1, xmm2
  f20f5eca
  SDM 2A DIVSD; 1 4.8.4 Table 4-9
divsd_minus_two_thirds_nearest: x1=r:c000000000000000 x2=r:4008000000000000 mx=1f80 => x1=r:bfe5555555555555 mx=1fa0 f=*
divsd_minus_two_thirds_down: x1=r:c000000000000000 x2=r:4008000000000000 mx=3f80 => x1=r:bfe5555555555556 mx=3fa0 f=*
divsd_minus_two_thirds_up: x1=r:c000000000000000 x2=r:4008000000000000 mx=5f80 => x1=r:bfe5555555555555 mx=5fa0 f=*
divsd_minus_two_thirds_zero: x1=r:c000000000000000 x2=r:4008000000000000 mx=7f80 => x1=r:bfe5555555555555 mx=7fa0 f=*
@ mulsd xmm1, xmm2
  f20f59ca
  SDM 2B MULSD; 1 4.8.4 Table 4-9
mulsd_tenth_squared_nearest: x1=r:3fb999999999999a x2=r:3fb999999999999a mx=1f80 => x1=r:3f847ae147ae147c mx=1fa0 f=*
mulsd_tenth_squared_down: x1=r:3fb999999999999a x2=r:3fb999999999999a mx=3f80 => x1=r:3f847ae147ae147b mx=3fa0 f=*
mulsd_tenth_squared_up: x1=r:3fb999999999999a x2=r:3fb999999999999a mx=5f80 => x1=r:3f847ae147ae147c mx=5fa0 f=*
mulsd_tenth_squared_zero: x1=r:3fb999999999999a x2=r:3fb999999999999a mx=7f80 => x1=r:3f847ae147ae147b mx=7fa0 f=*
@ addsd xmm1, xmm2
  f20f58ca
  SDM 2A ADDSD; 1 4.8.4 Table 4-9
addsd_tenths_nearest: x1=r:3fb999999999999a x2=r:3fc999999999999a mx=1f80 => x1=r:3fd3333333333334 mx=1fa0 f=*
addsd_tenths_down: x1=r:3fb999999999999a x2=r:3fc999999999999a mx=3f80 => x1=r:3fd3333333333333 mx=3fa0 f=*
addsd_tenths_up: x1=r:3fb999999999999a x2=r:3fc999999999999a mx=5f80 => x1=r:3fd3333333333334 mx=5fa0 f=*
addsd_tenths_zero: x1=r:3fb999999999999a x2=r:3fc999999999999a mx=7f80 => x1=r:3fd3333333333333 mx=7fa0 f=*
@ sqrtsd xmm1, xmm2
  f20f51ca
  SDM 2B SQRTSD; 1 4.8.4 Table 4-9
sqrtsd_two_nearest: x2=r:4000000000000000 mx=1f80 => x1=r:3ff6a09e667f3bcd mx=1fa0 f=*
sqrtsd_two_down: x2=r:4000000000000000 mx=3f80 => x1=r:3ff6a09e667f3bcc mx=3fa0 f=*
sqrtsd_two_up: x2=r:4000000000000000 mx=5f80 => x1=r:3ff6a09e667f3bcd mx=5fa0 f=*
sqrtsd_two_zero: x2=r:4000000000000000 mx=7f80 => x1=r:3ff6a09e667f3bcc mx=7fa0 f=*
@ sqrtss xmm1, xmm2
  f30f51ca
  SDM 2B SQRTSS; 1 4.8.4 Table 4-9
sqrtss_three_nearest: x2=s:40400000 mx=1f80 => x1=s:3fddb3d7 mx=1fa0 f=*
sqrtss_three_down: x2=s:40400000 mx=3f80 => x1=s:3fddb3d7 mx=3fa0 f=*
sqrtss_three_up: x2=s:40400000 mx=5f80 => x1=s:3fddb3d8 mx=5fa0 f=*
sqrtss_three_zero: x2=s:40400000 mx=7f80 => x1=s:3fddb3d7 mx=7fa0 f=*
@ subsd xmm1, xmm1
  f20f5cc9
  SDM 2B SUBSD; 1 4.8.3.1
subsd_exact_zero_sign_nearest: x1=r:3ff0000000000000 mx=1f80 => x1=r:0000000000000000 f=*
subsd_exact_zero_sign_down: x1=r:3ff0000000000000 mx=3f80 => x1=r:8000000000000000 f=*
subsd_exact_zero_sign_up: x1=r:3ff0000000000000 mx=5f80 => x1=r:0000000000000000 f=*
subsd_exact_zero_sign_zero: x1=r:3ff0000000000000 mx=7f80 => x1=r:0000000000000000 f=*
";

const FP_OVERFLOW_UNDERFLOW: &str = r"
@ mulss xmm1, xmm2
  f30f59ca
  SDM 2B MULSS; 1 4.9.1.4 Table 4-11
mulss_positive_overflow_nearest: x1=s:7f7fffff x2=s:40000000 mx=1f80 => x1=s:7f800000 mx=1fa8 f=*
mulss_positive_overflow_down: x1=s:7f7fffff x2=s:40000000 mx=3f80 => x1=s:7f7fffff mx=3fa8 f=*
mulss_positive_overflow_up: x1=s:7f7fffff x2=s:40000000 mx=5f80 => x1=s:7f800000 mx=5fa8 f=*
mulss_positive_overflow_zero: x1=s:7f7fffff x2=s:40000000 mx=7f80 => x1=s:7f7fffff mx=7fa8 f=*
mulss_negative_overflow_nearest: x1=s:ff7fffff x2=s:40000000 mx=1f80 => x1=s:ff800000 mx=1fa8 f=*
mulss_negative_overflow_down: x1=s:ff7fffff x2=s:40000000 mx=3f80 => x1=s:ff800000 mx=3fa8 f=*
mulss_negative_overflow_up: x1=s:ff7fffff x2=s:40000000 mx=5f80 => x1=s:ff7fffff mx=5fa8 f=*
mulss_negative_overflow_zero: x1=s:ff7fffff x2=s:40000000 mx=7f80 => x1=s:ff7fffff mx=7fa8 f=*
@ addsd xmm1, xmm2
  f20f58ca
  SDM 2A ADDSD; 1 4.9.1.4 Table 4-11
addsd_overflow_nearest: x1=r:7fefffffffffffff x2=r:7fefffffffffffff mx=1f80 => x1=r:7ff0000000000000 mx=1fa8 f=*
addsd_overflow_down: x1=r:7fefffffffffffff x2=r:7fefffffffffffff mx=3f80 => x1=r:7fefffffffffffff mx=3fa8 f=*
addsd_overflow_up: x1=r:7fefffffffffffff x2=r:7fefffffffffffff mx=5f80 => x1=r:7ff0000000000000 mx=5fa8 f=*
addsd_overflow_zero: x1=r:7fefffffffffffff x2=r:7fefffffffffffff mx=7f80 => x1=r:7fefffffffffffff mx=7fa8 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 2A ADDSS; 1 4.9.1.4 Table 4-11
addss_rounds_below_overflow_threshold: x1=s:7f7fffff x2=s:72ffffff => x1=s:7f7fffff mx=1fa0 f=*
addss_rounds_at_overflow_threshold: x1=s:7f7fffff x2=s:73000000 => x1=s:7f800000 mx=1fa8 f=*
@ addss xmm1, xmm2; mulss xmm3, xmm4; divss xmm5, xmm6
  f30f58ca f30f59dc f30f5eee
  SDM 1 4.8.3.3
infinity_arithmetic_is_exact: x1=s:7f800000 x2=s:ff7fffff x3=s:ff800000 x4=s:c0000000 x5=s:3f800000 x6=s:ff800000 => x1=s:7f800000 x3=s:7f800000 x5=s:80000000 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 4.9.1.5; 1 11.5.2.5
mulss_exact_denormal_sets_no_flags: x1=s:00800000 x2=s:3f000000 => x1=s:00400000 mx=1f80 f=*
mulss_inexact_denormal_nearest: x1=s:00800001 x2=s:3f000000 mx=1f80 => x1=s:00400000 mx=1fb0 f=*
mulss_inexact_denormal_down: x1=s:00800001 x2=s:3f000000 mx=3f80 => x1=s:00400000 mx=3fb0 f=*
mulss_inexact_denormal_up: x1=s:00800001 x2=s:3f000000 mx=5f80 => x1=s:00400001 mx=5fb0 f=*
mulss_inexact_denormal_zero: x1=s:00800001 x2=s:3f000000 mx=7f80 => x1=s:00400000 mx=7fb0 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 4.9.1.5; 1 11.5.2.5; 1 4.9.1.2
mulss_min_denormal_halved_nearest: x1=s:00000001 x2=s:3f000000 mx=1f80 => x1=s:00000000 mx=1fb2 f=*
mulss_min_denormal_halved_down: x1=s:00000001 x2=s:3f000000 mx=3f80 => x1=s:00000000 mx=3fb2 f=*
mulss_min_denormal_halved_up: x1=s:00000001 x2=s:3f000000 mx=5f80 => x1=s:00000001 mx=5fb2 f=*
mulss_min_denormal_halved_zero: x1=s:00000001 x2=s:3f000000 mx=7f80 => x1=s:00000000 mx=7fb2 f=*
mulss_negative_min_denormal_halved_nearest: x1=s:80000001 x2=s:3f000000 mx=1f80 => x1=s:80000000 mx=1fb2 f=*
mulss_negative_min_denormal_halved_down: x1=s:80000001 x2=s:3f000000 mx=3f80 => x1=s:80000001 mx=3fb2 f=*
mulss_negative_min_denormal_halved_up: x1=s:80000001 x2=s:3f000000 mx=5f80 => x1=s:80000000 mx=5fb2 f=*
mulss_negative_min_denormal_halved_zero: x1=s:80000001 x2=s:3f000000 mx=7f80 => x1=s:80000000 mx=7fb2 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 4.9.1.5; 1 11.5.2.5 Table 4-12 note 1
mulss_tininess_is_after_rounding_not_tiny_nearest: x1=s:20000400 x2=s:1ffff800 mx=1f80 => x1=s:00800000 mx=1fa0 f=*
mulss_tininess_is_after_rounding_not_tiny_down: x1=s:20000400 x2=s:1ffff800 mx=3f80 => x1=s:007fffff mx=3fb0 f=*
mulss_tininess_is_after_rounding_not_tiny_up: x1=s:20000400 x2=s:1ffff800 mx=5f80 => x1=s:00800000 mx=5fa0 f=*
mulss_tininess_is_after_rounding_not_tiny_zero: x1=s:20000400 x2=s:1ffff800 mx=7f80 => x1=s:007fffff mx=7fb0 f=*
mulss_tiny_rounds_up_to_min_normal_nearest: x1=s:00800000 x2=s:3f7fffff mx=1f80 => x1=s:00800000 mx=1fb0 f=*
mulss_tiny_rounds_up_to_min_normal_down: x1=s:00800000 x2=s:3f7fffff mx=3f80 => x1=s:007fffff mx=3fb0 f=*
mulss_tiny_rounds_up_to_min_normal_up: x1=s:00800000 x2=s:3f7fffff mx=5f80 => x1=s:00800000 mx=5fb0 f=*
mulss_tiny_rounds_up_to_min_normal_zero: x1=s:00800000 x2=s:3f7fffff mx=7f80 => x1=s:007fffff mx=7fb0 f=*
@ subsd xmm1, xmm2
  f20f5cca
  SDM 1 4.9.1.5; 1 11.5.2.5
subsd_exact_denormal_result: x1=r:0010000000000001 x2=r:0010000000000000 => x1=r:0000000000000001 mx=1f80 f=*
@ divsd xmm1, xmm2
  f20f5eca
  SDM 1 4.9.1.5; 1 11.5.2.5
divsd_min_normal_by_three: x1=r:0010000000000000 x2=r:4008000000000000 => x1=r:0005555555555555 mx=1fb0 f=*
";

const FP_FTZ_DAZ_DENORMALS: &str = r"
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 10.2.3.3; 1 11.5.2.5
ftz_flushes_inexact_tiny: x1=s:00800001 x2=s:3f000000 mx=9f80 => x1=s:00000000 mx=9fb0 f=*
ftz_flush_keeps_sign_of_true_result: x1=s:80800001 x2=s:3f000000 mx=9f80 => x1=s:80000000 mx=9fb0 f=*
ftz_round_up_still_flushes_to_zero: x1=s:00800001 x2=s:3f000000 mx=df80 => x1=s:00000000 mx=dfb0 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 10.2.3.3; 1 11.5.2.5; 1 11.5.2.2
ftz_does_not_flush_denormal_operand: x1=s:00400000 x2=s:40800000 mx=9f80 => x1=s:01000000 mx=9f82 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 10.2.3.3; 1 11.5.2.5
ftz_result_rounded_to_min_normal_is_kept: x1=s:20000400 x2=s:1ffff800 mx=9f80 => x1=s:00800000 mx=9fa0 f=*
ftz_tiny_that_would_round_to_min_normal_is_flushed: x1=s:00800000 x2=s:3f7fffff mx=9f80 => x1=s:00000000 mx=9fb0 f=*
@ movaps xmm1, xmm2; andps xmm1, xmm2
  0f28ca 0f54ca
  SDM 1 10.2.3.3
ftz_ignored_by_moves_and_logic: x2=d:1,80000001,00400000,7f800001 mx=9fc0 => x1=d:1,80000001,00400000,7f800001 f=*
@ mulss xmm1, xmm2
  !f30f59ca
  SDM 1 10.2.3.3; 1 4.9.1.5
ftz_ignored_when_underflow_unmasked: x1=s:00800000 x2=s:3f000000 mx=9780 => mx=9790 f=* ! XM
@ mulsd xmm1, xmm2
  f20f59ca
  SDM 1 10.2.3.3; 1 11.5.2.6; APM 1 4.2.2 (the flush itself is inexact, so UE and PE)
ftz_exact_tiny_result_is_zero: x1=r:8010000000000000 x2=r:3fe0000000000000 mx=9f80 => x1=r:8000000000000000 mx=9fb0 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 10.2.3.4
daz_add_denormals: x1=s:00000001 x2=s:007fffff mx=1fc0 => x1=s:00000000 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 10.2.3.4
daz_keeps_operand_sign: x1=s:80000001 x2=s:3f800000 mx=1fc0 => x1=s:80000000 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 10.2.3.4; 1 11.5.2.3
daz_divide_by_denormal_is_divide_by_zero: x1=s:3f800000 x2=s:80000001 mx=1fc0 => x1=s:ff800000 mx=1fc4 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 10.2.3.4; 1 11.5.2.1
daz_denormal_over_denormal_is_invalid: x1=s:00000001 x2=s:00000001 mx=1fc0 => x1=s:ffc00000 mx=1fc1 f=*
@ mulsd xmm1, xmm2
  f20f59ca
  SDM 1 10.2.3.4; 1 11.5.2.1
daz_infinity_times_denormal_is_invalid: x1=r:7ff0000000000000 x2=r:0000000000000001 mx=1fc0 => x1=r:fff8000000000000 mx=1fc1 f=*
@ sqrtss xmm1, xmm2
  f30f51ca
  SDM 1 10.2.3.4; 2B SQRTSS
daz_sqrt_negative_denormal_is_negative_zero: x2=s:80000001 mx=1fc0 => x1=s:80000000 f=*
@ comiss xmm1, xmm2
  0f2fca
  SDM 1 10.2.3.4; 2A COMISS
daz_compare_denormal_equals_zero: x1=s:00000001 x2=s:80000000 mx=1fc0 => f=cpaZso
@ minss xmm1, xmm2
  f30f5dca
  SDM 1 10.2.3.4; 2B MINSS
daz_min_returns_second_operand_as_zero: x1=s:00000001 x2=s:80000001 mx=1fc0 => x1=s:80000000 f=*
@ cvtss2si eax, xmm1
  f30f2dc1
  SDM 1 10.2.3.4
daz_cvtss2si_round_up_is_zero: x1=s:00000001 mx=5fc0 => rax=0 f=*
@ cvtss2sd xmm1, xmm2
  f30f5aca
  SDM 1 10.2.3.4
daz_cvtss2sd_is_zero: x2=s:80000001 mx=1fc0 => x1=r:8000000000000000 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 10.2.3.4
daz_does_not_flush_results: x1=s:00800000 x2=s:3f000000 mx=1fc0 => x1=s:00400000 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 4.9.1.2; 1 11.5.2.2
denormal_operand_sets_de: x1=s:00000001 x2=s:00000001 => x1=s:00000002 mx=1f82 f=*
denormal_add_to_normal_sets_de_pe: x1=s:3f800000 x2=s:00000001 => x1=s:3f800000 mx=1fa2 f=*
denormal_sum_to_min_normal_is_exact: x1=s:007fffff x2=s:00000001 => x1=s:00800000 mx=1f82 f=*
@ cvtss2si eax, xmm1
  f30f2dc1
  SDM 1 11.5.2.2
cvtss2si_denormal_no_de: x1=s:00000001 => rax=0 mx=1fa0 f=*
@ cvtss2si eax, xmm1
  f30f2dc1
  SDM 1 11.5.2.2; 2A CVTSS2SI
cvtss2si_denormal_round_up_is_one: x1=s:00000001 mx=5f80 => rax=1 mx=5fa0 f=*
@ cvtss2sd xmm1, xmm2
  f30f5aca
  SDM 1 4.9.1.2; 1 11.5.2.2
cvtss2sd_denormal_is_exact_and_sets_de: x2=s:00000001 => x1=r:36a0000000000000 mx=1f82 f=*
@ rcpss xmm1, xmm2; rsqrtss xmm3, xmm2
  f30f53ca f30f52da
  SDM 1 11.5.2.2
rcpss_rsqrtss_signal_nothing: x2=s:7f800001 => x1=s:7fc00001 x3=s:7fc00001 mx=1f80 f=*
@ rcpps xmm1, xmm2; rsqrtps xmm3, xmm2
  0f53ca 0f52da
  SDM 2B RCPPS Table (0, inf)
rcpps_special_values: x2=d:00000000,80000000,7f800000,7f800000 => x1=d:7f800000,ff800000,00000000,00000000 x3=d:7f800000,ff800000,00000000,00000000 mx=1f80 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 D.4.2.3 Table D-14 (DE not asserted; see the undefined list)
denormal_divided_by_zero_sets_ze: x1=s:00000001 x2=s:80000000 => x1=s:ff800000 mx=~2:1f84 f=*
";

const FP_NAN_INVALID_ZERO_DIVIDE: &str = r"
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 4.8.3.5 Table 4-8
addss_qnan_qnan: x1=s:7fc00123 x2=s:ffc00456 => x1=s:7fc00123 mx=1f80 f=*
addss_qnan_snan: x1=s:7fc00123 x2=s:ff800abc => x1=s:7fc00123 mx=1f81 f=*
addss_snan_qnan: x1=s:7f800789 x2=s:ffc00456 => x1=s:7fc00789 mx=1f81 f=*
addss_snan_snan: x1=s:7f800789 x2=s:ff800abc => x1=s:7fc00789 mx=1f81 f=*
addss_qnan_value: x1=s:ffc00456 x2=s:3f800000 => x1=s:ffc00456 mx=1f80 f=*
addss_value_qnan: x1=s:3f800000 x2=s:ffc00456 => x1=s:ffc00456 mx=1f80 f=*
addss_snan_value: x1=s:ff800abc x2=s:3f800000 => x1=s:ffc00abc mx=1f81 f=*
addss_value_snan: x1=s:3f800000 x2=s:7f800789 => x1=s:7fc00789 mx=1f81 f=*
@ subsd xmm1, xmm2
  f20f5cca
  SDM 1 4.8.3.5 Table 4-8
subsd_qnan_snan_returns_first_operand: x1=r:7ff8000000000123 x2=r:fff0000000000456 => x1=r:7ff8000000000123 mx=1f81 f=*
subsd_two_qnans_returns_first_operand: x1=r:fff8000000000123 x2=r:7ff8000000000456 => x1=r:fff8000000000123 f=*
@ mulsd xmm1, xmm2
  f20f59ca
  SDM 1 4.8.3.5 Table 4-8
mulsd_qnan_snan_returns_first_operand: x1=r:7ff8000000000123 x2=r:fff0000000000456 => x1=r:7ff8000000000123 mx=1f81 f=*
mulsd_two_qnans_returns_first_operand: x1=r:fff8000000000123 x2=r:7ff8000000000456 => x1=r:fff8000000000123 f=*
@ divsd xmm1, xmm2
  f20f5eca
  SDM 1 4.8.3.5 Table 4-8
divsd_qnan_snan_returns_first_operand: x1=r:7ff8000000000123 x2=r:fff0000000000456 => x1=r:7ff8000000000123 mx=1f81 f=*
divsd_two_qnans_returns_first_operand: x1=r:fff8000000000123 x2=r:7ff8000000000456 => x1=r:fff8000000000123 f=*
@ sqrtss xmm1, xmm2
  f30f51ca
  SDM 1 4.8.3.5 Table 4-8
sqrtss_snan_is_quieted: x2=s:ff800abc => x1=s:ffc00abc mx=1f81 f=*
@ sqrtsd xmm1, xmm2
  f20f51ca
  SDM 1 4.8.3.5 Table 4-8
sqrtsd_negative_qnan_passes_through: x2=r:fff8000000000abc => x1=r:fff8000000000abc f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 4.9.2
qnan_over_zero_is_not_divide_by_zero: x1=s:7fc00123 x2=s:00000000 => x1=s:7fc00123 f=*
snan_over_zero_is_invalid_only: x1=s:7f800789 x2=s:00000000 => x1=s:7fc00789 mx=1f81 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 4.9.2 (priority 2 before 4)
qnan_with_denormal_sets_no_de: x1=s:7fc00123 x2=s:00000001 => x1=s:7fc00123 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 4.9.2 (priority 1 before 4)
snan_with_denormal_sets_only_ie: x1=s:00000001 x2=s:7f800789 => x1=s:7fc00789 mx=1f81 f=*
@ subss xmm1, xmm2
  f30f5cca
  SDM 1 11.5.2.1 Table 11-1; 1 4.8.3.7
inf_minus_inf_is_default_nan: x1=s:7f800000 x2=s:7f800000 => x1=s:ffc00000 mx=1f81 f=*
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 11.5.2.1 Table 11-1; 1 4.8.3.7
inf_plus_neg_inf_is_default_nan: x1=s:7f800000 x2=s:ff800000 => x1=s:ffc00000 mx=1f81 f=*
@ mulss xmm1, xmm2
  f30f59ca
  SDM 1 11.5.2.1 Table 11-1; 1 4.8.3.7
zero_times_inf_is_default_nan: x1=s:80000000 x2=s:7f800000 => x1=s:ffc00000 mx=1f81 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 11.5.2.1 Table 11-1; 1 4.8.3.7
zero_over_zero_is_default_nan: x1=s:00000000 x2=s:80000000 => x1=s:ffc00000 mx=1f81 f=*
inf_over_inf_is_default_nan: x1=s:ff800000 x2=s:7f800000 => x1=s:ffc00000 mx=1f81 f=*
@ sqrtsd xmm1, xmm2
  f20f51ca
  SDM 1 11.5.2.1 Table 11-1; 1 4.8.3.7
sqrtsd_negative_is_default_nan: x2=r:bff0000000000000 => x1=r:fff8000000000000 mx=1f81 f=*
@ sqrtsd xmm1, xmm2
  f20f51ca
  SDM 2B SQRTSD; 1 11.5.2.1 (except zero)
sqrtsd_negative_zero_is_negative_zero: x2=r:8000000000000000 => x1=r:8000000000000000 f=*
@ divss xmm1, xmm2; divsd xmm3, xmm4
  f30f5eca f20f5edc
  SDM 1 4.9.1.3
divide_by_zero_signs: x1=s:3f800000 x2=s:80000000 x3=r:c000000000000000 x4=r:8000000000000000 => x1=s:ff800000 x3=r:7ff0000000000000 mx=1f84 f=*
@ divss xmm1, xmm2
  f30f5eca
  SDM 1 11.5.2.3 (finite non-zero operand only)
infinity_over_zero_is_exact: x1=s:7f800000 x2=s:80000000 => x1=s:ff800000 f=*
";

const FP_MIN_MAX_COMPARE: &str = r"
@ minss xmm1, xmm2; maxss xmm3, xmm4; minss xmm5, xmm6; maxss xmm7, xmm8
  f30f5dca f30f5fdc f30f5dee f3410f5ff8
  SDM 2B MINSS; 2B MAXSS; 1 11.5.2.1 Table 11-1
min_max_zeros_return_second: x1=s:00000000 x2=s:80000000 x3=s:80000000 x4=s:00000000 x5=s:80000000 x6=s:00000000 x7=s:00000000 x8=s:80000000 => x1=s:80000000 x3=s:00000000 x5=s:00000000 x7=s:80000000 f=*
@ minss xmm1, xmm2
  f30f5dca
  SDM 2B MINSS; 2B MAXSS; 1 11.5.2.1 Table 11-1
minss_qnan_first_returns_second: x1=s:7fc00123 x2=s:3f800000 => x1=s:3f800000 mx=1f81 f=*
@ maxss xmm1, xmm2
  f30f5fca
  SDM 2B MINSS; 2B MAXSS; 1 11.5.2.1 Table 11-1
maxss_qnan_second_returns_second: x1=s:3f800000 x2=s:ffc00456 => x1=s:ffc00456 mx=1f81 f=*
maxss_snan_second_is_not_quieted: x1=s:7fc00123 x2=s:7f800789 => x1=s:7f800789 mx=1f81 f=*
@ minpd xmm1, xmm2; maxpd xmm3, xmm2
  660f5dca 660f5fda
  SDM 2B MINPD; 2B MAXPD; 1 11.5.2.1 Table 11-1
minpd_lanes: x1=q:3ff0000000000000,7ff8000000000001 x2=q:bff0000000000000,4000000000000000 x3=q:3ff0000000000000,7ff0000000000000 => x1=q:bff0000000000000,4000000000000000 x3=q:3ff0000000000000,7ff0000000000000 mx=1f81 f=*
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_greater: x1=s:40000000 x2=s:3f800000 => f=cpazso
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_greater: x1=s:40000000 x2=s:3f800000 => f=cpazso
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_less: x1=s:3f800000 x2=s:40000000 => f=Cpazso
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_less: x1=s:3f800000 x2=s:40000000 => f=Cpazso
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_equal: x1=s:3f800000 x2=s:3f800000 => f=cpaZso
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_equal: x1=s:3f800000 x2=s:3f800000 => f=cpaZso
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_zeros_equal: x1=s:00000000 x2=s:80000000 => f=cpaZso
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_zeros_equal: x1=s:00000000 x2=s:80000000 => f=cpaZso
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_infinities: x1=s:ff800000 x2=s:7f800000 => f=Cpazso
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_infinities: x1=s:ff800000 x2=s:7f800000 => f=Cpazso
@ comiss xmm1, xmm2
  0f2fca
  SDM 2A COMISS; 2B UCOMISS
comiss_qnan_sets_ie: x1=s:7fc00123 x2=s:3f800000 => f=CPaZso mx=1f81
@ ucomiss xmm1, xmm2
  0f2eca
  SDM 2A COMISS; 2B UCOMISS
ucomiss_qnan_sets_nothing: x1=s:7fc00123 x2=s:3f800000 => f=CPaZso
ucomiss_snan_sets_ie: x1=s:3f800000 x2=s:7f800789 => f=CPaZso mx=1f81
@ ucomisd xmm1, xmm2
  660f2eca
  SDM 2A COMISD; 2B UCOMISD; 1 4.9.1.2; 1 11.5.2.2
ucomisd_denormal_sets_de: x1=r:0000000000000001 x2=r:0000000000000000 => f=cpazso mx=1f82
@ comisd xmm1, xmm2
  !660f2fca
  SDM 2A COMISD (EFLAGS not updated)
comisd_qnan_unmasked_invalid_keeps_eflags: x1=r:7ff8000000000001 x2=r:3ff0000000000000 mx=1f00 => mx=1f01 f=* ! XM
@ cmpps xmm1, xmm2, 0
  0fc2ca00
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_eq_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:0,ffffffff,0,0 mx=1f80 f=*
@ cmpsd xmm1, xmm2, 0
  f20fc2ca00
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_eq_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:0000000000000000 mx=1f81 f=*
@ cmpps xmm1, xmm2, 1
  0fc2ca01
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_lt_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:ffffffff,0,0,0 mx=1f81 f=*
@ cmpsd xmm1, xmm2, 1
  f20fc2ca01
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_lt_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:0000000000000000 mx=1f81 f=*
@ cmpps xmm1, xmm2, 2
  0fc2ca02
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_le_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:ffffffff,ffffffff,0,0 mx=1f81 f=*
@ cmpsd xmm1, xmm2, 2
  f20fc2ca02
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_le_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:0000000000000000 mx=1f81 f=*
@ cmpps xmm1, xmm2, 3
  0fc2ca03
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_unord_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:0,0,0,ffffffff mx=1f80 f=*
@ cmpsd xmm1, xmm2, 3
  f20fc2ca03
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_unord_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:ffffffffffffffff mx=1f81 f=*
@ cmpps xmm1, xmm2, 4
  0fc2ca04
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_neq_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:ffffffff,0,ffffffff,ffffffff mx=1f80 f=*
@ cmpsd xmm1, xmm2, 4
  f20fc2ca04
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_neq_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:ffffffffffffffff mx=1f81 f=*
@ cmpps xmm1, xmm2, 5
  0fc2ca05
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_nlt_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:0,ffffffff,ffffffff,ffffffff mx=1f81 f=*
@ cmpsd xmm1, xmm2, 5
  f20fc2ca05
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_nlt_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:ffffffffffffffff mx=1f81 f=*
@ cmpps xmm1, xmm2, 6
  0fc2ca06
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_nle_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:0,0,ffffffff,ffffffff mx=1f81 f=*
@ cmpsd xmm1, xmm2, 6
  f20fc2ca06
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_nle_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:ffffffffffffffff mx=1f81 f=*
@ cmpps xmm1, xmm2, 7
  0fc2ca07
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpps_ord_less_equal_greater_qnan: x1=d:3f800000,80000000,40000000,7fc00123 x2=d:40000000,00000000,3f800000,3f800000 => x1=d:ffffffff,ffffffff,ffffffff,0 mx=1f80 f=*
@ cmpsd xmm1, xmm2, 7
  f20fc2ca07
  SDM 2A CMPSS Table 3-1 predicates 0-7; 1 11.5.2.1
cmpsd_ord_snan_always_invalid: x1=r:3ff0000000000000 x2=r:7ff0000000000001 => x1=r:0000000000000000 mx=1f81 f=*
";

const FP_CONVERSIONS: &str = r"
@ cvtss2si eax, xmm1
  f30f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtss2si_3f000000_nearest: x1=s:3f000000 rax=ffffffffffffffff mx=1f80 => rax=0 mx=1fa0 f=*
cvtss2si_3f000000_down: x1=s:3f000000 rax=ffffffffffffffff mx=3f80 => rax=0 mx=3fa0 f=*
cvtss2si_3f000000_up: x1=s:3f000000 rax=ffffffffffffffff mx=5f80 => rax=1 mx=5fa0 f=*
cvtss2si_3f000000_zero: x1=s:3f000000 rax=ffffffffffffffff mx=7f80 => rax=0 mx=7fa0 f=*
cvtss2si_3fc00000_nearest: x1=s:3fc00000 rax=ffffffffffffffff mx=1f80 => rax=2 mx=1fa0 f=*
cvtss2si_3fc00000_down: x1=s:3fc00000 rax=ffffffffffffffff mx=3f80 => rax=1 mx=3fa0 f=*
cvtss2si_3fc00000_up: x1=s:3fc00000 rax=ffffffffffffffff mx=5f80 => rax=2 mx=5fa0 f=*
cvtss2si_3fc00000_zero: x1=s:3fc00000 rax=ffffffffffffffff mx=7f80 => rax=1 mx=7fa0 f=*
cvtss2si_40200000_nearest: x1=s:40200000 rax=ffffffffffffffff mx=1f80 => rax=2 mx=1fa0 f=*
cvtss2si_40200000_down: x1=s:40200000 rax=ffffffffffffffff mx=3f80 => rax=2 mx=3fa0 f=*
cvtss2si_40200000_up: x1=s:40200000 rax=ffffffffffffffff mx=5f80 => rax=3 mx=5fa0 f=*
cvtss2si_40200000_zero: x1=s:40200000 rax=ffffffffffffffff mx=7f80 => rax=2 mx=7fa0 f=*
cvtss2si_bf000000_nearest: x1=s:bf000000 rax=ffffffffffffffff mx=1f80 => rax=0 mx=1fa0 f=*
cvtss2si_bf000000_down: x1=s:bf000000 rax=ffffffffffffffff mx=3f80 => rax=ffffffff mx=3fa0 f=*
cvtss2si_bf000000_up: x1=s:bf000000 rax=ffffffffffffffff mx=5f80 => rax=0 mx=5fa0 f=*
cvtss2si_bf000000_zero: x1=s:bf000000 rax=ffffffffffffffff mx=7f80 => rax=0 mx=7fa0 f=*
cvtss2si_bfc00000_nearest: x1=s:bfc00000 rax=ffffffffffffffff mx=1f80 => rax=fffffffe mx=1fa0 f=*
cvtss2si_bfc00000_down: x1=s:bfc00000 rax=ffffffffffffffff mx=3f80 => rax=fffffffe mx=3fa0 f=*
cvtss2si_bfc00000_up: x1=s:bfc00000 rax=ffffffffffffffff mx=5f80 => rax=ffffffff mx=5fa0 f=*
cvtss2si_bfc00000_zero: x1=s:bfc00000 rax=ffffffffffffffff mx=7f80 => rax=ffffffff mx=7fa0 f=*
@ cvttss2si eax, xmm1; cvttss2si rcx, xmm2
  f30f2cc1 f3480f2cca
  SDM 2A CVTTSS2SI; 1 4.8.4.2
cvttss2si_truncates_regardless_of_rc: x1=s:3fffffff x2=s:bfffffff mx=5f80 => rax=1 rcx=ffffffffffffffff mx=5fa0 f=*
@ cvtss2si eax, xmm1
  f30f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtss2si_two_pow_31_is_indefinite: x1=s:4f000000 rax=ffffffffffffffff => rax=80000000 mx=1f81 f=*
cvtss2si_minus_two_pow_31_is_exact: x1=s:cf000000 => rax=80000000 f=*
@ cvtsd2si eax, xmm1
  f20f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtsd2si_rounds_out_of_range: x1=r:41dfffffffe00000 => rax=80000000 mx=1f81 f=*
@ cvttsd2si eax, xmm1
  f20f2cc1
  SDM 2A CVTTSD2SI
cvttsd2si_same_value_is_in_range: x1=r:41dfffffffe00000 => rax=7fffffff mx=1fa0 f=*
@ cvtsd2si eax, xmm1
  f20f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtsd2si_negative_tie_in_range: x1=r:c1e0000000100000 => rax=80000000 mx=1fa0 f=*
cvtsd2si_negative_round_down_out_of_range: x1=r:c1e0000000100000 mx=3f80 => rax=80000000 mx=3f81 f=*
@ cvttsd2si eax, xmm1
  f20f2cc1
  SDM 2A CVTTSD2SI
cvttsd2si_negative_fraction_in_range: x1=r:c1e00000001fffff => rax=80000000 mx=1fa0 f=*
@ cvttsd2si eax, xmm1; cvttsd2si rcx, xmm1
  f20f2cc1 f2480f2cc9
  SDM 2A CVTTSD2SI
cvttsd2si_minus_two_pow_31_minus_one: x1=r:c1e0000000200000 => rax=80000000 rcx=ffffffff7fffffff mx=1f81 f=*
@ cvtsd2si rax, xmm1
  f2480f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtsd2si64_two_pow_63_is_indefinite: x1=r:43e0000000000000 => rax=8000000000000000 mx=1f81 f=*
@ cvttsd2si rax, xmm1
  f2480f2cc1
  SDM 2A CVTTSD2SI
cvttsd2si64_largest_below_two_pow_63: x1=r:43dfffffffffffff => rax=7ffffffffffffc00 f=*
@ cvtsd2si rax, xmm1
  f2480f2dc1
  SDM 2A CVTSS2SI; 2A CVTSD2SI; 1 4.8.4
cvtsd2si64_minus_two_pow_63_exact: x1=r:c3e0000000000000 => rax=8000000000000000 f=*
@ cvttss2si rax, xmm1
  f3480f2cc1
  SDM 1 11.5.2.1 Table 11-1
cvttss2si_qnan_is_indefinite: x1=s:7fc00123 => rax=8000000000000000 mx=1f81 f=*
@ cvtsd2si eax, xmm1
  f20f2dc1
  SDM 1 11.5.2.1 Table 11-1
cvtsd2si_infinity_is_indefinite: x1=r:7ff0000000000000 rax=ffffffffffffffff => rax=80000000 mx=1f81 f=*
@ cvtsi2ss xmm1, eax
  f30f2ac8
  SDM 2A CVTSI2SS; 1 4.8.4 Table 4-9
cvtsi2ss_16777217_nearest: rax=1000001 mx=1f80 => x1=s:4b800000 mx=1fa0 f=*
cvtsi2ss_16777217_down: rax=1000001 mx=3f80 => x1=s:4b800000 mx=3fa0 f=*
cvtsi2ss_16777217_up: rax=1000001 mx=5f80 => x1=s:4b800001 mx=5fa0 f=*
cvtsi2ss_16777217_zero: rax=1000001 mx=7f80 => x1=s:4b800000 mx=7fa0 f=*
cvtsi2ss_minus_16777219_nearest: rax=12345678fefffffd mx=1f80 => x1=s:cb800002 mx=1fa0 f=*
cvtsi2ss_minus_16777219_down: rax=12345678fefffffd mx=3f80 => x1=s:cb800002 mx=3fa0 f=*
cvtsi2ss_minus_16777219_up: rax=12345678fefffffd mx=5f80 => x1=s:cb800001 mx=5fa0 f=*
cvtsi2ss_minus_16777219_zero: rax=12345678fefffffd mx=7f80 => x1=s:cb800001 mx=7fa0 f=*
@ cvtsi2sd xmm1, rax
  f2480f2ac8
  SDM 2A CVTSI2SD; 1 4.8.4 Table 4-9
cvtsi2sd64_two_pow_53_plus_one_nearest: rax=20000000000001 mx=1f80 => x1=r:4340000000000000 mx=1fa0 f=*
cvtsi2sd64_two_pow_53_plus_one_down: rax=20000000000001 mx=3f80 => x1=r:4340000000000000 mx=3fa0 f=*
cvtsi2sd64_two_pow_53_plus_one_up: rax=20000000000001 mx=5f80 => x1=r:4340000000000001 mx=5fa0 f=*
cvtsi2sd64_two_pow_53_plus_one_zero: rax=20000000000001 mx=7f80 => x1=r:4340000000000000 mx=7fa0 f=*
@ cvtsi2ss xmm1, rax
  f3480f2ac8
  SDM 2A CVTSI2SS; 1 4.8.4 Table 4-9
cvtsi2ss64_int64_max_nearest: rax=7fffffffffffffff mx=1f80 => x1=s:5f000000 mx=1fa0 f=*
cvtsi2ss64_int64_max_down: rax=7fffffffffffffff mx=3f80 => x1=s:5effffff mx=3fa0 f=*
cvtsi2ss64_int64_max_up: rax=7fffffffffffffff mx=5f80 => x1=s:5f000000 mx=5fa0 f=*
cvtsi2ss64_int64_max_zero: rax=7fffffffffffffff mx=7f80 => x1=s:5effffff mx=7fa0 f=*
@ cvtsi2sd xmm1, eax
  f20f2ac8
  SDM 2A CVTSI2SD
cvtsi2sd32_min_is_exact: rax=80000000 => x1=r:c1e0000000000000 f=*
@ cvtsi2sd xmm1, rax
  f2480f2ac8
  SDM 2A CVTSI2SD
cvtsi2sd_zero_is_positive_zero_in_round_down: rax=0 mx=3f80 => x1=r:0000000000000000 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 2A CVTSD2SS; 1 4.8.4 Table 4-9
cvtsd2ss_pi_nearest: x2=r:400921fb54442d18 mx=1f80 => x1=s:40490fdb mx=1fa0 f=*
cvtsd2ss_pi_down: x2=r:400921fb54442d18 mx=3f80 => x1=s:40490fda mx=3fa0 f=*
cvtsd2ss_pi_up: x2=r:400921fb54442d18 mx=5f80 => x1=s:40490fdb mx=5fa0 f=*
cvtsd2ss_pi_zero: x2=r:400921fb54442d18 mx=7f80 => x1=s:40490fda mx=7fa0 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 2A CVTSD2SS; 1 4.9.1.4 Table 4-11
cvtsd2ss_overflow: x2=r:c7f0000000000000 => x1=s:ff800000 mx=1fa8 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 1 4.9.1.5; 1 11.5.2.5
cvtsd2ss_exact_denormal: x2=r:3800000000000000 => x1=s:00400000 mx=1f80 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 1 10.2.3.3; 1 11.5.2.5
cvtsd2ss_ftz_tiny: x2=r:b690000000000001 mx=9f80 => x1=s:80000000 mx=9fb0 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 1 4.9.1.2; 1 11.5.2.2; 1 4.9.1.5; 1 11.5.2.5
cvtsd2ss_double_denormal_sets_de: x2=r:0000000000000001 => x1=s:00000000 mx=1fb2 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 1 D.4.2.2 Table D-12
cvtsd2ss_snan_is_quieted: x2=r:7ff0000020000000 => x1=s:7fc00001 mx=1f81 f=*
@ cvtss2sd xmm1, xmm2
  f30f5aca
  SDM 1 D.4.2.2 Table D-11
cvtss2sd_snan_is_quieted: x2=s:ff800001 => x1=r:fff8000020000000 mx=1f81 f=*
@ cvtpd2ps xmm1, xmm2
  660f5aca
  SDM 2A CVTPD2PS
cvtpd2ps_zeroes_upper_half: x2=q:3ff0000000000000,c000000000000000 => x1=d:3f800000,c0000000,0,0 f=*
@ cvtps2pd xmm1, xmm2
  0f5aca
  SDM 2A CVTPS2PD
cvtps2pd_uses_low_pair: x2=d:3f800000,c0000000,7f800001,00000001 => x1=q:3ff0000000000000,c000000000000000 mx=1f80 f=*
@ cvtdq2ps xmm1, xmm2
  0f5bca
  SDM 2A CVTDQ2PS
cvtdq2ps_rounds: x2=d:1000001,80000000,7fffffff,ffffffff => x1=d:4b800000,cf000000,4f000000,bf800000 mx=1fa0 f=*
@ cvtdq2pd xmm1, xmm2
  f30fe6ca
  SDM 2A CVTDQ2PD
cvtdq2pd_is_exact: x2=d:80000000,7fffffff,1,2 => x1=q:c1e0000000000000,41dfffffffc00000 f=*
@ cvtps2dq xmm1, xmm2
  660f5bca
  SDM 2A CVTPS2DQ
cvtps2dq_mixed: x2=d:40200000,4f000000,7fc00123,bfc00000 => x1=d:2,80000000,80000000,fffffffe mx=1fa1 f=*
@ cvttps2dq xmm1, xmm2
  f30f5bca
  SDM 2A CVTTPS2DQ
cvttps2dq_mixed: x2=d:bfc00000,cf000000,ff800000,4effffff => x1=d:ffffffff,80000000,80000000,7fffff80 mx=1fa1 f=*
@ cvtpd2dq xmm1, xmm2
  f20fe6ca
  SDM 2A CVTPD2DQ
cvtpd2dq_zeroes_upper_half: x2=q:4004000000000000,c004000000000000 => x1=d:2,fffffffe,0,0 mx=1fa0 f=*
@ cvttpd2dq xmm1, xmm2
  660fe6ca
  SDM 2A CVTTPD2DQ
cvttpd2dq_zeroes_upper_half: x2=q:400fffffffffffff,c1e0000000200000 => x1=d:3,80000000,0,0 mx=1fa1 f=*
@ cvtsd2ss xmm1, xmm2
  f20f5aca
  SDM 1 D.4.2.2 Table D-12
cvtsd2ss_qnan_payload_is_truncated: x2=r:fffc0000ffffffff => x1=s:ffe00007 f=*
@ cvtss2sd xmm1, xmm2
  f30f5aca
  SDM 1 D.4.2.2 Table D-11
cvtss2sd_qnan_payload_is_extended: x2=s:7fc00001 => x1=r:7ff8000020000000 f=*
";

const FP_PACKED_AND_STICKY: &str = r"
@ mulps xmm1, xmm2
  0f59ca
  SDM 1 11.5.3.1 Figure 11-9
mulps_ors_lane_flags: x1=d:00400000,3f800000,7f7fffff,00800001 x2=d:40800000,40000000,40000000,3f000000 => x1=d:01000000,40000000,7f800000,00400000 mx=1fba f=*
@ addps xmm1, xmm2
  0f58ca
  SDM 2A ADDPS
addps_lanes_are_independent: x1=d:3f800000,bf800000,7f800000,00000000 x2=d:3f800000,3f800000,3f800000,80000000 => x1=d:40000000,00000000,7f800000,00000000 f=*
@ divpd xmm1, xmm2
  660f5eca
  SDM 2A DIVPD
divpd_mixed_flags: x1=q:3ff0000000000000,0 x2=q:0,0 => x1=q:7ff0000000000000,fff8000000000000 mx=1f85 f=*
@ sqrtps xmm1, xmm2
  0f51ca
  SDM 2B SQRTPS
sqrtps_lanes: x2=d:40800000,80000000,bf800000,7f800000 => x1=d:40000000,80000000,ffc00000,7f800000 mx=1f81 f=*
@ divss xmm1, xmm2; addss xmm3, xmm4
  f30f5eca f30f58dc
  SDM 1 10.2.3.1
exception_flags_are_sticky: x1=s:3f800000 x2=s:00000000 x3=s:3f800000 x4=s:3f800000 mx=1fa0 => x1=s:7f800000 x3=s:40000000 mx=1fa4 f=*
@ addsd xmm1, xmm2; mulss xmm3, xmm4
  f20f58ca f30f59dc
  SDM 2A ADDSD; 2B MULSS
scalar_ops_preserve_upper_lanes: x1=q:3ff0000000000000,7ff0000000000001 x2=q:3ff0000000000000,7ff0000000000001 x3=d:40000000,7f800001,00000001,ffffffff x4=d:40000000,7f800001,00000001,ffffffff => x1=q:4000000000000000,7ff0000000000001 x3=d:40800000,7f800001,00000001,ffffffff mx=1f80 f=*
";

const FP_MXCSR_AND_UNMASKED: &str = r"
@ ldmxcsr [rsi]; stmxcsr [rdi]
  0fae16 0fae1f
  SDM 2A LDMXCSR; 2B STMXCSR
stmxcsr_after_ldmxcsr: rsi=D rdi=D+8 m0=ffff0000 m8=00000000 => m8=ffff0000 mx=ffff f=*
@ ldmxcsr [rsi]
  !0fae16
  SDM 2A LDMXCSR; 1 10.2.3
ldmxcsr_reserved_bit_is_gp: rsi=D m0=801f0100 => ! GP
@ ldmxcsr [rsi]; addss xmm1, xmm2
  0fae16 f30f58ca
  SDM 1 10.2.3.1; 2A LDMXCSR
ldmxcsr_unmasked_flag_does_not_trap: rsi=D m0=01000000 x1=s:3f800000 x2=s:3f800000 => x1=s:40000000 mx=1 f=*
@ divss xmm1, xmm2; ldmxcsr [rsi]; divss xmm3, xmm2
  f30f5eca 0fae16 f30f5eda
  SDM 2A LDMXCSR; 1 4.8.4 Table 4-9
ldmxcsr_changes_following_rounding: rsi=D m0=803f0000 x1=s:3f800000 x2=s:40400000 x3=s:3f800000 => x1=s:3eaaaaab x3=s:3eaaaaaa mx=3fa0 f=*
@ divss xmm1, xmm2
  !f30f5eca
  SDM 1 11.5.3.2; 3A 7.15 Interrupt 19
unmasked_invalid_faults_before_write: x1=s:00000000 x2=s:00000000 mx=1f00 => mx=1f01 f=* ! XM
unmasked_divide_by_zero_faults_before_write: x1=s:3f800000 x2=s:00000000 mx=1d80 => mx=1d84 f=* ! XM
@ addss xmm1, xmm2
  !f30f58ca
  SDM 1 11.5.3.2; 3A 7.15 Interrupt 19
unmasked_denormal_faults_before_write: x1=s:00000001 x2=s:3f800000 mx=1e80 => mx=1e82 f=* ! XM
@ divss xmm1, xmm2
  !f30f5eca
  SDM 1 11.5.3.2; 3A 7.15 Interrupt 19
unmasked_precision_faults_before_write: x1=s:3f800000 x2=s:40400000 mx=f80 => mx=fa0 f=* ! XM
@ mulss xmm1, xmm2
  !f30f59ca
  SDM 1 4.9.1.6; 1 D.4.2.3 Tables D-16 and D-17; APM 1 4.10.2.8
unmasked_underflow_exact_tiny_faults_before_write: x1=s:00800000 x2=s:3f000000 mx=1780 => mx=1790 f=* ! XM
unmasked_overflow_faults_before_write: x1=s:7f7fffff x2=s:7f7fffff mx=1b80 => mx=1ba8 f=* ! XM
masked_overflow_with_precision_unmasked_faults: x1=s:7f7fffff x2=s:40000000 mx=f80 => mx=fa8 f=* ! XM
unmasked_underflow_exact_until_denormalized_sets_ue: x1=s:00800001 x2=s:3f000000 mx=1780 => mx=~20:1790 f=* ! XM
unmasked_underflow_inexact_sets_ue_and_pe: x1=s:00800001 x2=s:3f000001 mx=1780 => mx=17b0 f=* ! XM
@ mov eax, 7; addss xmm3, xmm3; divss xmm1, xmm2; mov ecx, 9
  b807000000 f30f58db !f30f5eca b909000000
  SDM 1 11.5.3.2; 3A 7.15 Interrupt 19
unmasked_fault_is_precise: x1=s:3f800000 x2=s:00000000 x3=s:3f800000 mx=1d80 => rax=7 x3=s:40000000 mx=1d84 f=* ! XM
@ divps xmm1, xmm2
  !0f5eca
  SDM 1 11.5.3.2; 3A 7.15 Interrupt 19
unmasked_packed_lane_leaves_whole_destination: x1=d:3f800000,3f800000,40000000,40800000 x2=d:40000000,00000000,40000000,40000000 mx=1d80 => mx=1d84 f=* ! XM
@ addss xmm1, xmm2
  f30f58ca
  SDM 1 11.5.2.1
masked_qnan_with_invalid_unmasked_does_not_fault: x1=s:7fc00123 x2=s:3f800000 mx=1f00 => x1=s:7fc00123 f=*
@ addss xmm1, xmm2
  !f30f58ca
  SDM 1 11.5.3.2 (steps 1-3)
unmasked_pre_exception_hides_post_exceptions: x1=s:3f800000 x2=s:00000001 mx=0e80 => mx=0e82 f=* ! XM
";

const FP_BEYOND_SSE2: &str = r"
@ roundss xmm1, xmm5, 0; roundss xmm2, xmm5, 1; roundss xmm3, xmm5, 2; roundss xmm4, xmm5, 3
  660f3a0acd00 660f3a0ad501 660f3a0add02 660f3a0ae503
  SDM 2B ROUNDSS
roundss_imm_modes: x5=s:c0200000 x1=d:0,0,0,0 x2=d:0,0,0,0 x3=d:0,0,0,0 x4=d:0,0,0,0 => x1=s:c0000000 x2=s:c0400000 x3=s:c0000000 x4=s:c0000000 mx=1fa0 f=*
@ roundsd xmm1, xmm2, 8
  660f3a0bca08
  SDM 2B ROUNDSD (imm8[3])
roundsd_suppress_precision: x2=r:bfd0000000000000 => x1=r:8000000000000000 mx=1f80 f=*
@ roundps xmm1, xmm2, 4
  660f3a08ca04
  SDM 2B ROUNDPS (imm8[2])
roundps_uses_mxcsr_rc: x2=d:3f000000,bf000000,3fc00000,c0200000 mx=5f80 => x1=d:3f800000,80000000,40000000,c0000000 mx=5fa0 f=*
@ haddps xmm1, xmm2; hsubpd xmm3, xmm4; addsubps xmm5, xmm6
  f20f7cca 660f7ddc f20fd0ee
  SDM 2A HADDPS; 2A HSUBPD; 2A ADDSUBPS
haddps_hsubpd_addsubps: x1=d:3f800000,40000000,40400000,40800000 x2=d:40a00000,40c00000,40e00000,41000000 x3=q:4000000000000000,3ff0000000000000 x4=q:4008000000000000,4010000000000000 x5=d:3f800000,3f800000,3f800000,3f800000 x6=d:3f800000,3f800000,40000000,40000000 => x1=d:40400000,40e00000,41300000,41700000 x3=q:3ff0000000000000,bff0000000000000 x5=d:00000000,40000000,bf800000,40400000 f=*
@ dpps xmm1, xmm2, 0x7a
  660f3a40ca7a
  SDM 2A DPPS
dpps_mask: x1=d:3f800000,40000000,40400000,40800000 x2=d:3f800000,3f800000,3f800000,3f800000 => x1=d:0,40c00000,0,40c00000 f=*
@ movddup xmm1, xmm2; movsldup xmm3, xmm2; movshdup xmm4, xmm2
  f20f12ca f30f12da f30f16e2
  SDM 2B MOVDDUP; 2B MOVSLDUP; 2B MOVSHDUP
movddup_movsldup_movshdup: x2=d:7f800001,2,3,4 => x1=d:7f800001,2,7f800001,2 x3=d:7f800001,7f800001,3,3 x4=d:2,2,4,4 f=*
";

const INSTRUCTION_LENGTH: &str = r"
@ .byte 0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x01,0xd8
  !666666666666666666666666666601d8
  SDM 3A 7.15 Interrupt 13 (instruction length over 15 bytes)
sixteen_byte_redundant_operand_size_prefixes: => ! GP
@ .byte 0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x05,0x34,0x12
  666666666666666666666666053412
  SDM 2A 2.2.1 (15-byte limit); 2A ADD
fifteen_bytes_ending_in_the_immediate_execute: rax=ffffffffffff0001 => rax=ffffffffffff1235 f=cPazso
@ .byte 0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x05,0x34,0x12
  !66666666666666666666666666053412
  SDM 3A 7.15 Interrupt 13 (instruction length over 15 bytes)
sixteenth_byte_in_the_immediate_is_gp: rax=1 => ! GP
@ mov eax, 1; .byte 0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x66,0x05,0x34,0x12
  b801000000 !66666666666666666666666666053412
  SDM 3A 7.15 Interrupt 13 (instruction length over 15 bytes)
overlong_after_an_instruction_retires_it_first: rax=ffffffffffffffff => rax=1 ! GP
";

const PAGE_CROSSING: &str = r"
@ movups xmm0, [rsi-8]; movups [rdi-5], xmm0
  0f1046f8 0f1147fb
  SDM 2B MOVUPS; 1 4.1.1 (unaligned operands)
movups_crosses_contiguous_pages: rsi=D+1000 rdi=D+1000 mff8=000102030405060708090a0b0c0d0e0f => x0=b:00,01,02,03,04,05,06,07,08,09,0a,0b,0c,0d,0e,0f mffb=000102030405060708090a0b0c0d0e0f f=*
@ add qword ptr [rdi-3], 1
  488347fd01
  SDM 2A ADD; 1 4.1.1 (unaligned operands)
add_memory_crosses_contiguous_pages: rdi=D+1000 mffd=ffffffffffffffff => mffd=0000000000000000 f=CPAZso
@ push rax; pop rbx
  50 5b
  SDM 2B PUSH; 2B POP
push_pop_cross_contiguous_pages: rsp=D+1004 rax=1122334455667788 => rbx=1122334455667788 mffc=8877665544332211 f=*
";

const EXACT_UNMASKED_OVERFLOW: &str = r"
@ mulss xmm1, xmm2
  !f30f59ca
  SDM 1 D.4.2.3 Table D-16 (PE only if inexact); APM 1 4.10.2.8
unmasked_overflow_exact_sets_only_oe: x1=s:7f7fffff x2=s:40000000 mx=1b80 => mx=1b88 f=* ! XM
unmasked_negative_overflow_exact_sets_only_oe: x1=s:ff7fffff x2=s:40000000 mx=1b80 => mx=1b88 f=* ! XM
unmasked_overflow_exact_sets_only_oe_down: x1=s:7f7fffff x2=s:40000000 mx=3b80 => mx=3b88 f=* ! XM
unmasked_overflow_exact_sets_only_oe_up: x1=s:7f7fffff x2=s:40000000 mx=5b80 => mx=5b88 f=* ! XM
unmasked_overflow_exact_sets_only_oe_zero: x1=s:7f7fffff x2=s:40000000 mx=7b80 => mx=7b88 f=* ! XM
@ addsd xmm1, xmm2
  !f20f58ca
  SDM 1 D.4.2.3 Table D-16 (PE only if inexact); APM 1 4.10.2.8
unmasked_overflow_exact_addsd: x1=r:7fefffffffffffff x2=r:7fefffffffffffff mx=1b80 => mx=1b88 f=* ! XM
@ divss xmm1, xmm2
  !f30f5eca
  SDM 1 D.4.2.3 Table D-16 (PE only if inexact); APM 1 4.10.2.8
unmasked_overflow_exact_divss: x1=s:7f7fffff x2=s:3f000000 mx=1b80 => mx=1b88 f=* ! XM
@ cvtsd2ss xmm1, xmm2
  !f20f5aca
  SDM 1 D.4.2.3 Table D-16 (PE only if inexact); APM 1 4.10.2.8
unmasked_overflow_exact_cvtsd2ss: x2=r:c7f0000000000000 mx=1b80 => mx=1b88 f=* ! XM
";

