// Original XJ380 integer pixel kernel; no upstream shader is copied.
// Mode: coverage. See tools/gen_intel_shaders.py for the dispatch contract.
// Expand the legal packed-word ramp into separate DWord pixel indices.
mov (8|M0) r9.0<1>:uw 0x76543210:v
mov (8|M0) r2.0<1>:ud r9.0<8;8,1>:uw
shl (1|M0) r3.0<1>:ud r0.1<0;1,0>:ud 3:ud
add (8|M0) r2.0<1>:ud r2.0<8;8,1>:ud r3.0<0;1,0>:ud
cmp (8|M0) (lt)f1.0 null<1>:ud r2.0<8;8,1>:ud r1.4<0;1,0>:ud
mul (1|M0) r8.0<1>:ud r0.6<0;1,0>:ud r1.0<0;1,0>:ud
add (1|M0) r8.0<1>:ud r8.0<0;1,0>:ud r1.1<0;1,0>:ud
shl (8|M0) r2.0<1>:ud r2.0<8;8,1>:ud 2:ud
add (8|M0) r3.0<1>:ud r2.0<8;8,1>:ud r8.0<0;1,0>:ud
(f1.0) send (8|M0) r4 r3 0xc 0x02106e00
mul (1|M0) r8.1<1>:ud r0.6<0;1,0>:ud r1.2<0;1,0>:ud
add (1|M0) r8.1<1>:ud r8.1<0;1,0>:ud r1.3<0;1,0>:ud
add (8|M0) r6.0<1>:ud r2.0<8;8,1>:ud r8.1<0;1,0>:ud
(f1.0) send (8|M0) r5 r6 0xc 0x02106e01
// Convert source byte order to the destination byte order once.
and (8|M0) r10.0<1>:ud r4.0<8;8,1>:ud 0xff:ud
shl (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud 16:ud
shr (8|M0) r11.0<1>:ud r4.0<8;8,1>:ud 16:ud
and (8|M0) r11.0<1>:ud r11.0<8;8,1>:ud 0xff:ud
or (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud r11.0<8;8,1>:ud
and (8|M0) r11.0<1>:ud r4.0<8;8,1>:ud 0xff00ff00:ud
or (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud r11.0<8;8,1>:ud
cmp (8|M0) (ne)f0.0 null<1>:ud r1.6<0;1,0>:ud 0:ud
(f0.0) mov (8|M0) r4.0<1>:ud r10.0<8;8,1>:ud
shr (8|M0) r10.0<1>:ud r4.0<8;8,1>:ud 24:ud
shr (8|M0) r11.0<1>:ud r5.0<8;8,1>:ud 24:ud
mov (8|M0) r24.0<1>:ud 255:ud
mul (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud r10.0<8;8,1>:ud
add (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud 127:ud
math.iqot (8|M0) r10.0<1>:ud r10.0<8;8,1>:ud r24.0<8;8,1>:ud
add (8|M0) r12.0<1>:ud -r10.0<8;8,1>:ud 255:ud
mul (8|M0) r13.0<1>:ud r11.0<8;8,1>:ud r12.0<8;8,1>:ud
add (8|M0) r13.0<1>:ud r13.0<8;8,1>:ud 127:ud
math.iqot (8|M0) r13.0<1>:ud r13.0<8;8,1>:ud r24.0<8;8,1>:ud
add (8|M0) r14.0<1>:ud r10.0<8;8,1>:ud r13.0<8;8,1>:ud
shl (8|M0) r7.0<1>:ud r14.0<8;8,1>:ud 24:ud
shr (8|M0) r18.0<1>:ud r14.0<8;8,1>:ud 1:ud
mov (8|M0) r19.0<1>:ud r14.0<8;8,1>:ud
cmp (8|M0) (eq)f0.0 null<1>:ud r19.0<8;8,1>:ud 0:ud
(f0.0) mov (8|M0) r19.0<1>:ud 1:ud
shr (8|M0) r15.0<1>:ud r4.0<8;8,1>:ud 0:ud
and (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud 255:ud
shr (8|M0) r16.0<1>:ud r5.0<8;8,1>:ud 0:ud
and (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud 255:ud
mul (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud r10.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r11.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r12.0<8;8,1>:ud
math.iqot (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r24.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r15.0<8;8,1>:ud r16.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r18.0<8;8,1>:ud
math.iqot (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r19.0<8;8,1>:ud
and (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud 255:ud
or (8|M0) r7.0<1>:ud r7.0<8;8,1>:ud r17.0<8;8,1>:ud
shr (8|M0) r15.0<1>:ud r4.0<8;8,1>:ud 8:ud
and (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud 255:ud
shr (8|M0) r16.0<1>:ud r5.0<8;8,1>:ud 8:ud
and (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud 255:ud
mul (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud r10.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r11.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r12.0<8;8,1>:ud
math.iqot (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r24.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r15.0<8;8,1>:ud r16.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r18.0<8;8,1>:ud
math.iqot (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r19.0<8;8,1>:ud
and (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud 255:ud
shl (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud 8:ud
or (8|M0) r7.0<1>:ud r7.0<8;8,1>:ud r17.0<8;8,1>:ud
shr (8|M0) r15.0<1>:ud r4.0<8;8,1>:ud 16:ud
and (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud 255:ud
shr (8|M0) r16.0<1>:ud r5.0<8;8,1>:ud 16:ud
and (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud 255:ud
mul (8|M0) r15.0<1>:ud r15.0<8;8,1>:ud r10.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r11.0<8;8,1>:ud
mul (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r12.0<8;8,1>:ud
math.iqot (8|M0) r16.0<1>:ud r16.0<8;8,1>:ud r24.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r15.0<8;8,1>:ud r16.0<8;8,1>:ud
add (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r18.0<8;8,1>:ud
math.iqot (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud r19.0<8;8,1>:ud
and (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud 255:ud
shl (8|M0) r17.0<1>:ud r17.0<8;8,1>:ud 16:ud
or (8|M0) r7.0<1>:ud r7.0<8;8,1>:ud r17.0<8;8,1>:ud
cmp (8|M0) (eq)f0.0 null<1>:ud r10.0<8;8,1>:ud 0:ud
(f0.0) mov (8|M0) r7.0<1>:ud r5.0<8;8,1>:ud
cmp (8|M0) (eq)f0.0 null<1>:ud r10.0<8;8,1>:ud 255:ud
(f0.0) mov (8|M0) r7.0<1>:ud r4.0<8;8,1>:ud
// Address/data payload is the contiguous pair R6/R7; R1 width masks tails.
(f1.0) send (8|M0) null r6 0xc 0x04026e02
mov (8|M0) r127.0<1>:ud r0.0<8;8,1>:ud
send (8|M0) null r127 0x7 0x02000010 {EOT}
