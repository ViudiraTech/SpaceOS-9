/*
 *       tools/subsystem_model_test.rs
 *       Adversarial ELF parsing regression tests using the kernel parser
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
extern crate alloc;
#[path="../src/user/elf_format.rs"]mod elf;
use elf::Source as _;
fn image()->Vec<u8>{let mut d=vec![0;4096];d[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");d[16..18].copy_from_slice(&2u16.to_le_bytes());d[18..20].copy_from_slice(&62u16.to_le_bytes());d[20..24].copy_from_slice(&1u32.to_le_bytes());d[24..32].copy_from_slice(&0x400080u64.to_le_bytes());d[32..40].copy_from_slice(&64u64.to_le_bytes());d[52..54].copy_from_slice(&64u16.to_le_bytes());d[54..56].copy_from_slice(&56u16.to_le_bytes());d[56..58].copy_from_slice(&1u16.to_le_bytes());d[64..68].copy_from_slice(&1u32.to_le_bytes());d[68..72].copy_from_slice(&5u32.to_le_bytes());d[80..88].copy_from_slice(&0x400000u64.to_le_bytes());d[96..104].copy_from_slice(&4096u64.to_le_bytes());d[104..112].copy_from_slice(&8192u64.to_le_bytes());d[112..120].copy_from_slice(&4096u64.to_le_bytes());d}
struct Bytes<'a>(&'a [u8]);
impl elf::Source for Bytes<'_>{
    fn size(&self)->u64{self.0.len() as u64}
    fn read(&self,offset:u64,buffer:&mut [u8])->Result<(),&'static str>{
        let start=usize::try_from(offset).map_err(|_|"offset")?;
        buffer.copy_from_slice(start.checked_add(buffer.len()).and_then(|end|self.0.get(start..end)).ok_or("read outside image")?);Ok(())
    }
}
fn parse(d:&[u8])->Result<elf::Plan,&'static str>{elf::parse(&Bytes(d),62,0x10000000,1<<47)}
fn header(d:&mut [u8],index:usize,kind:u32,flags:u32,offset:u64,address:u64,filesz:u64,memsz:u64,align:u64){
    let h=&mut d[64+index*56..][..56];
    h[..4].copy_from_slice(&kind.to_le_bytes());h[4..8].copy_from_slice(&flags.to_le_bytes());
    for (at,value) in [(8,offset),(16,address),(32,filesz),(40,memsz),(48,align)]{h[at..at+8].copy_from_slice(&value.to_le_bytes());}
}
fn spans(p:&elf::Plan)->Vec<(u64,u64,u32)>{p.ranges.iter().map(|r|(r.start,r.end,r.prot)).collect()}
#[test]fn valid_bss_and_phdr(){let p=parse(&image()).unwrap();assert_eq!(spans(&p),[(0x400000,0x402000,5)]);assert_eq!(p.span(),(0x400000,0x402000));assert_eq!(p.phdr,Some(0x400040));}
#[test]fn all_truncations_fail_without_unsafe_reads(){let d=image();for n in 0..d.len(){assert!(parse(&d[..n]).is_err(),"accepted truncation {n}");}}
#[test]fn header_stride_cannot_hide_fixed_size_read(){for size in [0u16,1,8,55,57,65535]{let mut d=image();d[54..56].copy_from_slice(&size.to_le_bytes());assert!(parse(&d).is_err());}}
#[test]fn range_overflow_is_rejected(){for off in [24usize,32,72,80,96,104]{let mut d=image();d[off..off+8].copy_from_slice(&u64::MAX.to_le_bytes());assert!(parse(&d).is_err(),"offset {off}");}}
#[test]fn user_kernel_boundary(){let mut d=image();d[80..88].copy_from_slice(&0xffff800000000000u64.to_le_bytes());assert!(parse(&d).is_err());}
#[test]fn pie_entry_and_segments_share_bias(){let mut d=image();d[16..18].copy_from_slice(&3u16.to_le_bytes());let p=parse(&d).unwrap();assert_eq!(p.entry,0x10400080);assert_eq!(p.phdr,Some(0x10400040));}
#[test]fn entry_must_be_executable(){let mut d=image();d[68..72].copy_from_slice(&4u32.to_le_bytes());assert!(parse(&d).is_err());}
#[test]fn wx_policy(){let mut d=image();d[68..72].copy_from_slice(&7u32.to_le_bytes());assert!(parse(&d).is_err());}
#[test]fn dynamic_elf_without_interp_rejected_when_dt_needed(){
    let mut d=image();
    d[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    d[56..58].copy_from_slice(&2u16.to_le_bytes()); // 2 phdrs
    // Seg 1: PT_DYNAMIC at offset 512, vaddr 0x400200, filesz 32, memsz 32
    let ph=120usize;
    d[ph..ph+4].copy_from_slice(&elf::PT_DYNAMIC.to_le_bytes());
    d[ph+4..ph+8].copy_from_slice(&4u32.to_le_bytes());
    d[ph+8..ph+16].copy_from_slice(&512u64.to_le_bytes());
    d[ph+16..ph+24].copy_from_slice(&0x400200u64.to_le_bytes());
    d[ph+32..ph+40].copy_from_slice(&32u64.to_le_bytes());
    d[ph+40..ph+48].copy_from_slice(&32u64.to_le_bytes());
    d[ph+48..ph+56].copy_from_slice(&8u64.to_le_bytes());
    // Static PIE with only DT_NULL (tag 0) succeeds:
    assert!(parse(&d).is_ok());
    // Dynamic binary/library with DT_NEEDED (tag 1) and no PT_INTERP is rejected:
    d[512..520].copy_from_slice(&1u64.to_le_bytes());
    assert!(parse(&d).is_err());
}
#[test]fn pt_phdr_and_relro_validation(){
    let mut d=image();
    d[56..58].copy_from_slice(&2u16.to_le_bytes());
    let ph=120usize;
    // PT_PHDR with wrong offset is rejected
    d[ph..ph+4].copy_from_slice(&elf::PT_PHDR.to_le_bytes());
    d[ph+4..ph+8].copy_from_slice(&4u32.to_le_bytes());
    d[ph+8..ph+16].copy_from_slice(&128u64.to_le_bytes());
    d[ph+16..ph+24].copy_from_slice(&0x400080u64.to_le_bytes());
    d[ph+32..ph+40].copy_from_slice(&112u64.to_le_bytes());
    d[ph+40..ph+48].copy_from_slice(&112u64.to_le_bytes());
    d[ph+48..ph+56].copy_from_slice(&8u64.to_le_bytes());
    assert!(parse(&d).is_err());
    // PT_PHDR matching phoff=64 and vaddr=0x400040 succeeds
    d[ph+8..ph+16].copy_from_slice(&64u64.to_le_bytes());
    d[ph+16..ph+24].copy_from_slice(&0x400040u64.to_le_bytes());
    assert!(parse(&d).is_ok());
}
#[test]fn zero_fill_tls_outside_the_image(){
    // As in Firefox: only .tbss, which starts where the last segment ends.
    let mut d=image();
    d[56..58].copy_from_slice(&2u16.to_le_bytes());
    header(&mut d,1,elf::PT_TLS,4,0,0x402000,0,0x38,8);
    let tls=parse(&d).unwrap().tls.expect("a static program gets its TLS block from the kernel");
    assert_eq!((tls.filesz,tls.memsz),(0,0x38));
    // The template itself still has to make sense...
    header(&mut d,1,elf::PT_TLS,4,0,0x402000,0x40,0x38,8);
    assert!(parse(&d).is_err());
    header(&mut d,1,elf::PT_TLS,4,0,0x402000,0,0x38,24);
    assert!(parse(&d).is_err());
    // ...unless there is an interpreter, whose business it is then.
    d[56..58].copy_from_slice(&3u16.to_le_bytes());
    d[512..528].copy_from_slice(b"/lib/ld-linux.so");
    d[528]=0;
    header(&mut d,2,elf::PT_INTERP,4,512,0x400200,17,17,1);
    let p=parse(&d).unwrap();
    assert_eq!(p.interpreter.as_deref(),Some("/lib/ld-linux.so"));
    assert!(p.tls.is_none());
}
#[test]fn segments_sharing_a_page(){
    // Read-only data that ends in the page where writable data begins.
    let mut d=image();
    d[56..58].copy_from_slice(&3u16.to_le_bytes());
    d.resize(0x4000,0);
    header(&mut d,1,elf::PT_LOAD,4,0x1000,0x401000,0x1800,0x1800,0x1000);
    header(&mut d,2,elf::PT_LOAD,6,0x2800,0x402800,0x100,0x2000,0x1000);
    header(&mut d,0,elf::PT_LOAD,5,0,0x400000,0x1000,0x1000,0x1000);
    let p=parse(&d).unwrap();
    assert_eq!(spans(&p),[(0x400000,0x401000,5),(0x401000,0x402000,1),(0x402000,0x403000,3),(0x403000,0x405000,3)]);
    // Order in the file does not matter.
    header(&mut d,1,elf::PT_LOAD,6,0x2800,0x402800,0x100,0x2000,0x1000);
    header(&mut d,2,elf::PT_LOAD,4,0x1000,0x401000,0x1800,0x1800,0x1000);
    assert_eq!(spans(&parse(&d).unwrap()),spans(&p));
    // Code may not end up writable that way.
    header(&mut d,2,elf::PT_LOAD,5,0x1000,0x401000,0x1800,0x1800,0x1000);
    assert!(parse(&d).is_err());
}
#[test]fn large_images_cost_no_more_than_their_headers(){
    // 4 GiB, of which the source hands out only the first page.
    struct Sparse(Vec<u8>);
    impl elf::Source for Sparse{
        fn size(&self)->u64{1<<32}
        fn read(&self,offset:u64,buffer:&mut [u8])->Result<(),&'static str>{
            Bytes(&self.0).read(offset,buffer)
        }
    }
    let mut d=image();
    header(&mut d,0,elf::PT_LOAD,5,0,0x400000,1<<32,1<<32,4096);
    let p=elf::parse(&Sparse(d),62,0x10000000,1<<47).unwrap();
    assert_eq!(spans(&p),[(0x400000,0x1_0040_0000,5)]);
}
#[test]fn deterministic_malformed_corpus_never_panics(){let original=image();let mut seed=0x391u64;for _ in 0..20000{let mut d=original.clone();for _ in 0..4{seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;let n=seed as usize%120;d[n]=seed as u8;}let _=parse(&d);}}
