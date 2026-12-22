//! Minimal PE32 (i386) image parser, shared by the recompiler and the runtime.

use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub struct Section {
    pub name: String,
    pub rva: u32,
    pub size: u32,
    pub exec: bool,
    pub write: bool,
}

#[derive(Debug, Clone)]
pub enum ImportName {
    Name(String),
    Ordinal(u16),
}

#[derive(Debug, Clone)]
pub struct Import {
    pub dll: String,
    pub name: ImportName,
    /// RVA of the IAT slot to patch.
    pub slot: u32,
}

#[derive(Debug, Clone)]
pub enum ExportTarget {
    Rva(u32),
    Forward(String),
}

#[derive(Debug, Clone)]
pub struct Export {
    pub ordinal: u32,
    pub name: Option<String>,
    pub target: ExportTarget,
}

pub struct Image {
    pub base: u32,
    pub entry: u32,
    pub is_dll: bool,
    /// Image as laid out in memory at `base` (not relocated).
    pub mem: Vec<u8>,
    pub sections: Vec<Section>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    /// RVAs of every HIGHLOW-relocated dword.
    pub relocs: BTreeSet<u32>,
    pub resources: (u32, u32),
    pub tls: (u32, u32),
}

type Res<T> = Result<T, String>;

fn rd16(b: &[u8], o: usize) -> Res<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| format!("read past end at {o:#x}"))
}
fn rd32(b: &[u8], o: usize) -> Res<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| format!("read past end at {o:#x}"))
}

impl Image {
    pub fn parse(file: &[u8]) -> Res<Image> {
        if file.get(..2) != Some(b"MZ") {
            return Err("not an MZ file".into());
        }
        let pe = rd32(file, 0x3c)? as usize;
        if file.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err("no PE signature".into());
        }
        if rd16(file, pe + 4)? != 0x14c {
            return Err("not an i386 image".into());
        }
        let nsec = rd16(file, pe + 6)? as usize;
        let optsize = rd16(file, pe + 20)? as usize;
        let is_dll = rd16(file, pe + 22)? & 0x2000 != 0;
        let opt = pe + 24;
        if rd16(file, opt)? != 0x10b {
            return Err("not PE32".into());
        }
        let entry = rd32(file, opt + 16)?;
        let base = rd32(file, opt + 28)?;
        let image_size = rd32(file, opt + 56)? as usize;
        let hdr_size = rd32(file, opt + 60)? as usize;
        let ndirs = rd32(file, opt + 92)? as usize;
        let dir = |i: usize| -> Res<(u32, u32)> {
            if i >= ndirs {
                return Ok((0, 0));
            }
            Ok((rd32(file, opt + 96 + i * 8)?, rd32(file, opt + 100 + i * 8)?))
        };

        let mut mem = vec![0u8; image_size];
        let h = hdr_size.min(file.len()).min(image_size);
        mem[..h].copy_from_slice(&file[..h]);
        let mut sections = vec![];
        for i in 0..nsec {
            let s = opt + optsize + i * 40;
            let name = file.get(s..s + 8).ok_or("bad section table")?;
            let vsize = rd32(file, s + 8)?;
            let rva = rd32(file, s + 12)?;
            let raw = rd32(file, s + 16)?;
            let off = rd32(file, s + 20)? as usize;
            let ch = rd32(file, s + 36)?;
            let n = raw.min(if vsize == 0 { raw } else { vsize }) as usize;
            let src = file.get(off..off + n).ok_or("section outside file")?;
            mem.get_mut(rva as usize..rva as usize + n).ok_or("section outside image")?.copy_from_slice(src);
            sections.push(Section {
                name: String::from_utf8_lossy(name).trim_end_matches('\0').to_string(),
                rva,
                size: if vsize == 0 { raw } else { vsize },
                exec: ch & 0x2000_0000 != 0,
                write: ch & 0x8000_0000 != 0,
            });
        }

        let mut img = Image {
            base, entry, is_dll, mem, sections,
            imports: vec![], exports: vec![], relocs: BTreeSet::new(),
            resources: dir(2)?, tls: dir(9)?,
        };
        img.parse_exports(dir(0)?)?;
        img.parse_imports(dir(1)?)?;
        img.parse_relocs(dir(5)?)?;
        Ok(img)
    }

    pub fn u16(&self, rva: u32) -> Res<u16> { rd16(&self.mem, rva as usize) }
    pub fn u32(&self, rva: u32) -> Res<u32> { rd32(&self.mem, rva as usize) }
    pub fn cstr(&self, rva: u32) -> Res<String> {
        let s = self.mem.get(rva as usize..).ok_or("string outside image")?;
        let n = s.iter().position(|&c| c == 0).ok_or("unterminated string")?;
        Ok(String::from_utf8_lossy(&s[..n]).into_owned())
    }
    pub fn is_code(&self, rva: u32) -> bool {
        self.sections.iter().any(|s| s.exec && rva >= s.rva && rva - s.rva < s.size)
    }

    /// Apply relocations so the image is laid out for `new_base`.
    pub fn rebase(&mut self, new_base: u32) -> Res<()> {
        let delta = new_base.wrapping_sub(self.base);
        if delta == 0 { return Ok(()); }
        if self.relocs.is_empty() { return Err("image has no relocations".into()); }
        for &r in &self.relocs {
            let v = rd32(&self.mem, r as usize)?.wrapping_add(delta);
            self.mem[r as usize..r as usize + 4].copy_from_slice(&v.to_le_bytes());
        }
        self.base = new_base;
        Ok(())
    }

    fn parse_exports(&mut self, (rva, size): (u32, u32)) -> Res<()> {
        if size == 0 { return Ok(()); }
        let ordbase = self.u32(rva + 16)?;
        let (nf, nn) = (self.u32(rva + 20)?, self.u32(rva + 24)?);
        let (af, an, ao) = (self.u32(rva + 28)?, self.u32(rva + 32)?, self.u32(rva + 36)?);
        let mut names = vec![None; nf as usize];
        let mut out = vec![];
        for i in 0..nn {
            let idx = self.u16(ao + i * 2)? as usize;
            let nm = self.cstr(self.u32(an + i * 4)?)?;
            match names.get_mut(idx) {
                Some(slot @ None) => *slot = Some(nm),
                // Several names may alias one ordinal.
                Some(Some(_)) => {
                    let t = self.export_target(self.u32(af + idx as u32 * 4)?, rva, size)?;
                    out.push(Export { ordinal: ordbase + idx as u32, name: Some(nm), target: t });
                }
                None => return Err("bad export ordinal".into()),
            }
        }
        for (i, name) in names.into_iter().enumerate() {
            let f = self.u32(af + i as u32 * 4)?;
            if f != 0 {
                out.push(Export { ordinal: ordbase + i as u32, name, target: self.export_target(f, rva, size)? });
            }
        }
        self.exports = out;
        Ok(())
    }
    fn export_target(&self, f: u32, dir: u32, size: u32) -> Res<ExportTarget> {
        Ok(if f >= dir && f < dir + size { ExportTarget::Forward(self.cstr(f)?) } else { ExportTarget::Rva(f) })
    }

    fn parse_imports(&mut self, (rva, size): (u32, u32)) -> Res<()> {
        if size == 0 { return Ok(()); }
        let mut out = vec![];
        let mut d = rva;
        loop {
            let (ilt, name, iat) = (self.u32(d)?, self.u32(d + 12)?, self.u32(d + 16)?);
            if name == 0 { break; }
            let dll = self.cstr(name)?.to_ascii_lowercase();
            let table = if ilt != 0 { ilt } else { iat };
            for i in 0.. {
                let v = self.u32(table + i * 4)?;
                if v == 0 { break; }
                let name = if v & 0x8000_0000 != 0 {
                    ImportName::Ordinal(v as u16)
                } else {
                    ImportName::Name(self.cstr(v + 2)?)
                };
                out.push(Import { dll: dll.clone(), name, slot: iat + i * 4 });
            }
            d += 20;
        }
        self.imports = out;
        Ok(())
    }

    fn parse_relocs(&mut self, (rva, size): (u32, u32)) -> Res<()> {
        let mut p = rva;
        while p + 8 <= rva + size {
            let (page, n) = (self.u32(p)?, self.u32(p + 4)?);
            if n < 8 { break; }
            for i in 0..(n - 8) / 2 {
                let e = self.u16(p + 8 + i * 2)?;
                match e >> 12 {
                    0 => {}
                    3 => { self.relocs.insert(page + (e & 0xfff) as u32); }
                    t => return Err(format!("unsupported relocation type {t}")),
                }
            }
            p += n;
        }
        Ok(())
    }
}
