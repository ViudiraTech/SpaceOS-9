// Original XJ380 integer pixel kernel; no upstream shader is copied.
// Mode: fill. R1.7 is the packed destination-format color; no surface is read.
// Packed V integers require 16-bit destination spacing (SKL PRM Vol. 7 p. 768).
mov (8|M0) r9.0<1>:uw 0x76543210:v
mov (8|M0) r2.0<1>:ud r9.0<8;8,1>:uw
shl (1|M0) r3.0<1>:ud r0.1<0;1,0>:ud 3:ud
add (8|M0) r2.0<1>:ud r2.0<8;8,1>:ud r3.0<0;1,0>:ud
cmp (8|M0) (lt)f1.0 null<1>:ud r2.0<8;8,1>:ud r1.4<0;1,0>:ud
shl (8|M0) r2.0<1>:ud r2.0<8;8,1>:ud 2:ud
mul (1|M0) r8.1<1>:ud r0.6<0;1,0>:ud r1.2<0;1,0>:ud
add (1|M0) r8.1<1>:ud r8.1<0;1,0>:ud r1.3<0;1,0>:ud
add (8|M0) r6.0<1>:ud r2.0<8;8,1>:ud r8.1<0;1,0>:ud
mov (8|M0) r7.0<1>:ud r1.7<0;1,0>:ud
(f1.0) send (8|M0) null r6 0xc 0x04026e02
mov (8|M0) r127.0<1>:ud r0.0<8;8,1>:ud
send (8|M0) null r127 0x7 0x02000010 {EOT}
