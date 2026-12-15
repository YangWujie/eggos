//! ELF64 executable headers and loader validation.
//!
//! The header layouts are shared with the kernel loader so host tests can
//! exercise the same validation used before any page-table changes.

pub const ELF_MAGIC: u32 = 0x464c_457f;
pub const ELF_PROG_LOAD: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Elfhdr {
    pub magic: u32,
    pub elf: [u8; 12],
    pub kind: u16,
    pub machine: u16,
    pub version: u32,
    pub entry: u64,
    pub phoff: u64,
    pub shoff: u64,
    pub flags: u32,
    pub ehsize: u16,
    pub phentsize: u16,
    pub phnum: u16,
    pub shentsize: u16,
    pub shnum: u16,
    pub shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Proghdr {
    pub kind: u32,
    pub flags: u32,
    pub off: u64,
    pub vaddr: u64,
    pub paddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

const _: () = assert!(core::mem::size_of::<Elfhdr>() == 64);
const _: () = assert!(core::mem::size_of::<Proghdr>() == 56);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    BadMagic,
    InvalidSegment,
    UnalignedSegment,
    AddressOutOfRange,
    FileOffsetOutOfRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadSegment {
    pub vaddr: u64,
    pub end: u64,
    pub file_off: u32,
    pub file_size: u32,
}

pub fn validate_elf_header(elf: &Elfhdr) -> Result<(), ElfError> {
    if elf.magic != ELF_MAGIC {
        return Err(ElfError::BadMagic);
    }
    Ok(())
}

/// Validate a `PT_LOAD` program header before allocating any user pages.
///
/// `user_top` is the highest exclusive user virtual address (the trapframe
/// base in xv6), and `page_size` is the target page size.
pub fn validate_load_segment(
    ph: &Proghdr,
    user_top: u64,
    page_size: u64,
) -> Result<LoadSegment, ElfError> {
    if ph.kind != ELF_PROG_LOAD || page_size == 0 || ph.memsz < ph.filesz {
        return Err(ElfError::InvalidSegment);
    }
    if !ph.vaddr.is_multiple_of(page_size) {
        return Err(ElfError::UnalignedSegment);
    }

    let end = ph
        .vaddr
        .checked_add(ph.memsz)
        .ok_or(ElfError::AddressOutOfRange)?;
    if end > user_top {
        return Err(ElfError::AddressOutOfRange);
    }

    let file_off = u32::try_from(ph.off).map_err(|_| ElfError::FileOffsetOutOfRange)?;
    let file_size = u32::try_from(ph.filesz).map_err(|_| ElfError::FileOffsetOutOfRange)?;
    file_off
        .checked_add(file_size)
        .ok_or(ElfError::FileOffsetOutOfRange)?;

    Ok(LoadSegment {
        vaddr: ph.vaddr,
        end,
        file_off,
        file_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(vaddr: u64, off: u64, filesz: u64, memsz: u64) -> Proghdr {
        Proghdr {
            kind: ELF_PROG_LOAD,
            flags: 0,
            off,
            vaddr,
            paddr: vaddr,
            filesz,
            memsz,
            align: 4096,
        }
    }

    #[test]
    fn validates_well_formed_segment() {
        let ph = segment(0x1000, 0x2000, 0x1000, 0x2000);
        let seg = validate_load_segment(&ph, 0x3fffe000, 4096).unwrap();
        assert_eq!(seg.vaddr, 0x1000);
        assert_eq!(seg.end, 0x3000);
        assert_eq!(seg.file_off, 0x2000);
        assert_eq!(seg.file_size, 0x1000);
    }

    #[test]
    fn rejects_bad_segment_bounds() {
        let top = 0x3fffe000;

        let mut ph = segment(0x1000, 0, 0x2000, 0x1000);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::InvalidSegment)
        );

        ph = segment(0x1001, 0, 0x1000, 0x1000);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::UnalignedSegment)
        );

        ph = segment(top, 0, 0, 0x1000);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::AddressOutOfRange)
        );

        ph = segment(0, 0, 0x1000, u64::MAX);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::AddressOutOfRange)
        );

        ph = segment(0, u64::from(u32::MAX) + 1, 0x1000, 0x1000);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::FileOffsetOutOfRange)
        );

        ph = segment(0, 0, u64::from(u32::MAX) + 1, u64::from(u32::MAX) + 1);
        assert_eq!(
            validate_load_segment(&ph, u64::MAX, 4096),
            Err(ElfError::FileOffsetOutOfRange)
        );

        ph = segment(0, u64::from(u32::MAX), 2, 2);
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::FileOffsetOutOfRange)
        );

        ph = segment(0, 0, 0, 0);
        ph.kind = 0;
        assert_eq!(
            validate_load_segment(&ph, top, 4096),
            Err(ElfError::InvalidSegment)
        );

        ph = segment(0, 0, 0, 0x1000);
        assert_eq!(
            validate_load_segment(&ph, top, 0),
            Err(ElfError::InvalidSegment)
        );
    }

    #[test]
    fn validates_magic() {
        let mut hdr = Elfhdr::default();
        assert_eq!(validate_elf_header(&hdr), Err(ElfError::BadMagic));
        hdr.magic = ELF_MAGIC;
        assert_eq!(validate_elf_header(&hdr), Ok(()));
    }
}
