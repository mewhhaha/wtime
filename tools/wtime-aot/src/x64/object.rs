//! ELF64 relocatable objects for the x86-64 library ABI.

use super::elf::ExportDef;

// Section indices are also the corresponding local section symbol indices.
#[derive(Clone, Copy)]
#[repr(u16)]
pub(super) enum Target {
    Text = 1,
    Rodata = 2,
    Guard = 3,
}

pub(super) struct Relocation {
    pub offset: u64,
    pub target: Target,
    pub addend: i64,
}

struct Section<'a> {
    name: &'static str,
    kind: u32,
    flags: u64,
    align: u64,
    data: &'a [u8],
    link: u32,
    info: u32,
    entry_size: u64,
}

impl<'a> Section<'a> {
    fn new(name: &'static str, kind: u32, flags: u64, align: u64, data: &'a [u8]) -> Self {
        Self {
            name,
            kind,
            flags,
            align,
            data,
            link: 0,
            info: 0,
            entry_size: 0,
        }
    }
}

fn symbol(table: &mut Vec<u8>, name: u32, info: u8, section: u16, value: u64, size: u64) {
    table.extend_from_slice(&name.to_le_bytes());
    table.extend_from_slice(&[info, 0]);
    table.extend_from_slice(&section.to_le_bytes());
    table.extend_from_slice(&value.to_le_bytes());
    table.extend_from_slice(&size.to_le_bytes());
}

fn encode_relocations(mut relocations: Vec<Relocation>, bytes: &[u8]) -> Result<Vec<u8>, String> {
    relocations.sort_unstable_by_key(|r| r.offset);
    let mut previous_end = 0;
    let mut out = Vec::new();
    for r in relocations {
        let end = r
            .offset
            .checked_add(4)
            .ok_or("ELF relocation offset overflow")?;
        if r.offset < previous_end || end > bytes.len() as u64 {
            return Err("overlapping or out-of-section ELF relocation".into());
        }
        previous_end = end;
        let info = (u64::from(r.target as u16) << 32) | 2; // R_X86_64_PC32
        out.extend_from_slice(&r.offset.to_le_bytes());
        out.extend_from_slice(&info.to_le_bytes());
        out.extend_from_slice(&r.addend.to_le_bytes());
    }
    Ok(out)
}

pub(super) fn valid_prefix(prefix: &str) -> bool {
    let mut bytes = prefix.bytes();
    let is_start = |byte: u8| byte == b'_' || byte.is_ascii_alphabetic();
    prefix.len() <= 64
        && bytes.next().is_some_and(is_start)
        && bytes.all(|byte| is_start(byte) || byte.is_ascii_digit())
}

pub(super) fn emit(
    prefix: &str,
    text: &[u8],
    rodata: &[u8],
    guard_pages: bool,
    exports: &[ExportDef<'_>],
    text_relocs: Vec<Relocation>,
    rodata_relocs: Vec<Relocation>,
) -> Result<Vec<u8>, String> {
    const SYMBOLS: u32 = 6;
    const STRINGS: u32 = 7;
    const SECTION_NAMES: u16 = 8;
    const FIRST_GLOBAL: u32 = 4;
    let text_rela = encode_relocations(text_relocs, text)?;
    let rodata_rela = encode_relocations(rodata_relocs, rodata)?;
    let mut strings = vec![0];
    let mut symbols = vec![0; 24];
    for target in [Target::Text, Target::Rodata, Target::Guard] {
        symbol(&mut symbols, 0, 3, target as u16, 0, 0); // STB_LOCAL | STT_SECTION
    }
    for export in exports {
        let name = strings.len() as u32;
        strings.extend_from_slice(prefix.as_bytes());
        strings.extend_from_slice(b"_");
        strings.extend_from_slice(export.name.as_bytes());
        strings.push(0);
        symbol(
            &mut symbols,
            name,
            0x12,
            Target::Text as u16,
            export.text_off,
            export.size,
        );
    }
    let guard = if guard_pages { &[0; 64][..] } else { &[] };
    let mut sections = [
        Section::new("", 0, 0, 0, &[]),
        Section::new(".text", 1, 0x6, 32, text),
        Section::new(".rodata", 1, 0x2, 16, rodata),
        Section::new(".bss", 8, 0x3, 16, guard),
        Section::new(".rela.text", 4, 0x40, 8, &text_rela),
        Section::new(".rela.rodata", 4, 0x40, 8, &rodata_rela),
        Section::new(".symtab", 2, 0, 8, &symbols),
        Section::new(".strtab", 3, 0, 1, &strings),
        Section::new(".shstrtab", 3, 0, 1, &[]),
        Section::new(".note.GNU-stack", 1, 0, 1, &[]),
    ];
    for (index, target) in [(4, Target::Text), (5, Target::Rodata)] {
        sections[index].link = SYMBOLS;
        sections[index].info = u32::from(target as u16);
        sections[index].entry_size = 24;
    }
    sections[SYMBOLS as usize].link = STRINGS;
    sections[SYMBOLS as usize].info = FIRST_GLOBAL;
    sections[SYMBOLS as usize].entry_size = 24;

    let mut names = Vec::new();
    let name_offsets: Vec<u32> = sections
        .iter()
        .map(|section| {
            let offset = names.len() as u32;
            names.extend_from_slice(section.name.as_bytes());
            names.push(0);
            offset
        })
        .collect();
    sections[SECTION_NAMES as usize].data = &names;

    let mut image = vec![0; 64];
    let mut headers = vec![0; 64];
    for (section, name) in sections.iter().zip(name_offsets).skip(1) {
        let offset = super::layout::align_up_checked(image.len(), section.align as usize)?;
        image.resize(offset, 0);
        if section.kind != 8 {
            // SHT_NOBITS reserves guard storage without file bytes.
            image.extend_from_slice(section.data);
        }
        headers.extend_from_slice(&name.to_le_bytes());
        headers.extend_from_slice(&section.kind.to_le_bytes());
        headers.extend_from_slice(&section.flags.to_le_bytes());
        headers.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
        headers.extend_from_slice(&(offset as u64).to_le_bytes());
        headers.extend_from_slice(&(section.data.len() as u64).to_le_bytes());
        headers.extend_from_slice(&section.link.to_le_bytes());
        headers.extend_from_slice(&section.info.to_le_bytes());
        headers.extend_from_slice(&section.align.to_le_bytes());
        headers.extend_from_slice(&section.entry_size.to_le_bytes());
    }
    let section_off = super::layout::align_up_checked(image.len(), 8)?;
    image.resize(section_off, 0);
    image.extend_from_slice(&headers);
    image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    image[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
    image[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    image[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    image[40..48].copy_from_slice(&(section_off as u64).to_le_bytes());
    image[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    image[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    image[60..62].copy_from_slice(&(sections.len() as u16).to_le_bytes());
    image[62..64].copy_from_slice(&SECTION_NAMES.to_le_bytes());
    Ok(image)
}
