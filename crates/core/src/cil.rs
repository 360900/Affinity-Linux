//! Minimal ECMA-335 reader: locates a method body in a .NET assembly and
//! patches its IL in place, so no .NET SDK is needed on the host.

use anyhow::{Context, Result, bail, ensure};

const NOP: u8 = 0x00;
const CALL: u8 = 0x28;

const MODULE: usize = 0x00;
const TYPE_REF: usize = 0x01;
const TYPE_DEF: usize = 0x02;
const FIELD_PTR: usize = 0x03;
const FIELD: usize = 0x04;
const METHOD_PTR: usize = 0x05;
const METHOD_DEF: usize = 0x06;
const PARAM_PTR: usize = 0x07;
const PARAM: usize = 0x08;
const INTERFACE_IMPL: usize = 0x09;
const MEMBER_REF: usize = 0x0A;
const MODULE_REF: usize = 0x1A;
const TYPE_SPEC: usize = 0x1B;
const ASSEMBLY_REF: usize = 0x23;

const TYPE_DEF_OR_REF: &[usize] = &[TYPE_DEF, TYPE_REF, TYPE_SPEC];
const RESOLUTION_SCOPE: &[usize] = &[MODULE, MODULE_REF, ASSEMBLY_REF, TYPE_REF];
const MEMBER_REF_PARENT: &[usize] = &[TYPE_DEF, TYPE_REF, MODULE_REF, METHOD_DEF, TYPE_SPEC];

#[derive(Debug, PartialEq, Eq)]
pub enum Patched {
    Now,
    Already,
}

/// NOPs `namespace.type::method` from its first instruction through its first
/// `call` to a method named `callee`. Byte-for-byte NOPs keep every offset,
/// branch and exception clause valid. Already-patched bodies are left alone.
pub fn nop_through_call(
    image: &mut [u8],
    namespace: &str,
    type_name: &str,
    method: &str,
    callee: &str,
) -> Result<Patched> {
    let assembly = Assembly::parse(image)?;
    let (start, len) = assembly.method_body(namespace, type_name, method)?;
    let code = &image[start..start + len];
    match call_end(code, callee, |token| assembly.member_name(token))? {
        Some(end) => {
            image[start..start + end].fill(NOP);
            Ok(Patched::Now)
        }
        None if code.first() == Some(&NOP) => Ok(Patched::Already),
        None => bail!("{namespace}.{type_name}::{method} has no call to {callee}"),
    }
}

/// End offset of the first `call` to `callee`, decoding every instruction
/// before it so the range ends on an instruction boundary.
fn call_end(
    code: &[u8],
    callee: &str,
    name_of: impl Fn(u32) -> Option<String>,
) -> Result<Option<usize>> {
    let mut pos = 0;
    while pos < code.len() {
        let len = instruction_len(&code[pos..]).with_context(|| format!("bad IL at {pos:#x}"))?;
        if code[pos] == CALL && name_of(u32_at(code, pos + 1)?).as_deref() == Some(callee) {
            return Ok(Some(pos + len));
        }
        pos += len;
    }
    Ok(None)
}

/// Opcode plus operand length (ECMA-335 Partition III).
fn instruction_len(code: &[u8]) -> Option<usize> {
    let op = *code.first()?;
    let len = match op {
        0xFE => {
            let operand = match *code.get(1)? {
                0x06 | 0x07 | 0x15 | 0x16 | 0x1C => 4,
                0x09..=0x0E => 2,
                0x12 | 0x19 => 1,
                0x08 | 0x10 | 0x1B | 0x1F.. => return None,
                _ => 0,
            };
            2 + operand
        }
        0x45 => 5 + 4 * u32_at(code, 1).ok()? as usize,
        0x0E..=0x13 | 0x1F | 0x2B..=0x37 | 0xDE => 2,
        0x20 | 0x22 | 0x27..=0x29 | 0x38..=0x44 | 0x6F..=0x75 | 0x79 | 0x7B..=0x81 => 5,
        0x8C | 0x8D | 0x8F | 0xA3..=0xA5 | 0xC2 | 0xC6 | 0xD0 | 0xDD => 5,
        0x21 | 0x23 => 9,
        0x24 | 0x77 | 0x78 | 0xA6..=0xB2 | 0xBB..=0xC1 | 0xC4 | 0xC5 | 0xC7..=0xCF => return None,
        0xE1..=0xFD | 0xFF => return None,
        _ => 1,
    };
    (len <= code.len()).then_some(len)
}

struct Assembly<'a> {
    data: &'a [u8],
    sections: Vec<(u32, u32, u32)>,
    strings: &'a [u8],
    tables: Tables,
}

struct Tables {
    rows: [u32; 64],
    offsets: [usize; 64],
    row_size: [usize; 64],
    wide_string: bool,
}

impl<'a> Assembly<'a> {
    fn parse(data: &'a [u8]) -> Result<Self> {
        ensure!(data.get(..2) == Some(b"MZ"), "not a PE file");
        let pe = u32_at(data, 0x3C)? as usize;
        ensure!(data.get(pe..pe + 4) == Some(b"PE\0\0"), "not a PE file");
        let sections_count = u16_at(data, pe + 6)? as usize;
        let optional = pe + 24;
        let optional_size = u16_at(data, pe + 20)? as usize;
        let directories = match u16_at(data, optional)? {
            0x10B => optional + 96,
            0x20B => optional + 112,
            magic => bail!("unknown PE optional header {magic:#x}"),
        };
        let sections = (0..sections_count)
            .map(|index| {
                let at = optional + optional_size + index * 40;
                let virtual_size = u32_at(data, at + 8)?;
                let raw_size = u32_at(data, at + 16)?;
                Ok((
                    u32_at(data, at + 12)?,
                    virtual_size.max(raw_size),
                    u32_at(data, at + 20)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut assembly = Assembly {
            data,
            sections,
            strings: &[],
            tables: Tables {
                rows: [0; 64],
                offsets: [0; 64],
                row_size: [0; 64],
                wide_string: false,
            },
        };

        let cli = assembly.offset(u32_at(data, directories + 14 * 8)?)?;
        let root = assembly.offset(u32_at(data, cli + 8)?)?;
        ensure!(u32_at(data, root)? == 0x424A_5342, "no .NET metadata");
        let version_len = u32_at(data, root + 12)? as usize;
        let streams = u16_at(data, root + 18 + version_len)? as usize;
        let mut at = root + 20 + version_len;
        let mut table_stream = None;
        for _ in 0..streams {
            let offset = root + u32_at(data, at)? as usize;
            let size = u32_at(data, at + 4)? as usize;
            let name_end = data[at + 8..]
                .iter()
                .position(|&b| b == 0)
                .context("unterminated stream name")?;
            let stream = data
                .get(offset..offset + size)
                .context("stream out of range")?;
            match &data[at + 8..at + 8 + name_end] {
                b"#~" => table_stream = Some(offset),
                b"#Strings" => assembly.strings = stream,
                b"#-" => bail!("uncompressed metadata is not supported"),
                _ => {}
            }
            at += 8 + (name_end + 4) / 4 * 4;
        }
        assembly.tables = Tables::parse(data, table_stream.context("no #~ stream")?)?;
        Ok(assembly)
    }

    fn offset(&self, rva: u32) -> Result<usize> {
        self.sections
            .iter()
            .find(|&&(va, size, _)| rva >= va && rva - va < size)
            .map(|&(va, _, raw)| (rva - va + raw) as usize)
            .with_context(|| format!("RVA {rva:#x} is outside every section"))
    }

    fn string(&self, index: u32) -> &str {
        let tail = self.strings.get(index as usize..).unwrap_or_default();
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        std::str::from_utf8(&tail[..end]).unwrap_or_default()
    }

    /// Column `col` (a byte offset into the row) of `table`'s 1-based `row`.
    fn cell(&self, table: usize, row: u32, col: usize, wide: bool) -> Result<u32> {
        let t = &self.tables;
        ensure!(
            row >= 1 && row <= t.rows[table],
            "row {row} of table {table:#x} is missing"
        );
        let at = t.offsets[table] + (row as usize - 1) * t.row_size[table] + col;
        if wide {
            u32_at(self.data, at)
        } else {
            u16_at(self.data, at).map(u32::from)
        }
    }

    fn name(&self, table: usize, row: u32, col: usize) -> Result<&str> {
        Ok(self.string(self.cell(table, row, col, self.tables.wide_string)?))
    }

    /// Name of a MethodDef or MemberRef token.
    fn member_name(&self, token: u32) -> Option<String> {
        let row = token & 0x00FF_FFFF;
        let name = match (token >> 24) as usize {
            METHOD_DEF => self.name(METHOD_DEF, row, 8),
            MEMBER_REF => self.name(MEMBER_REF, row, self.tables.coded(MEMBER_REF_PARENT)),
            _ => return None,
        };
        name.ok().map(str::to_owned)
    }

    /// File offset and length of the IL of the single method with a body.
    fn method_body(
        &self,
        namespace: &str,
        type_name: &str,
        method: &str,
    ) -> Result<(usize, usize)> {
        let t = &self.tables;
        ensure!(
            t.rows[METHOD_PTR] == 0,
            "indirect method tables are not supported"
        );
        let s = t.str_size();
        let (name_col, namespace_col) = (4, 4 + s);
        let method_list_col = 4 + 2 * s + t.coded(TYPE_DEF_OR_REF) + t.index(FIELD);
        let wide_methods = t.index(METHOD_DEF) == 4;
        let type_row = (1..=t.rows[TYPE_DEF])
            .find(|&row| {
                self.name(TYPE_DEF, row, name_col).ok() == Some(type_name)
                    && self.name(TYPE_DEF, row, namespace_col).ok() == Some(namespace)
            })
            .with_context(|| format!("type {namespace}.{type_name} not found"))?;
        let first = self.cell(TYPE_DEF, type_row, method_list_col, wide_methods)?;
        let end = if type_row < t.rows[TYPE_DEF] {
            self.cell(TYPE_DEF, type_row + 1, method_list_col, wide_methods)?
        } else {
            t.rows[METHOD_DEF] + 1
        };
        let mut bodies = (first..end)
            .filter(|&row| self.name(METHOD_DEF, row, 8).ok() == Some(method))
            .filter_map(|row| self.cell(METHOD_DEF, row, 0, true).ok())
            .filter(|&rva| rva != 0);
        let rva = bodies
            .next()
            .with_context(|| format!("{namespace}.{type_name}::{method} not found"))?;
        ensure!(bodies.next().is_none(), "{method} is overloaded");

        let header = self.offset(rva)?;
        let first_byte = *self.data.get(header).context("method body out of range")?;
        let (code, len) = match first_byte & 3 {
            2 => (header + 1, (first_byte >> 2) as usize),
            3 => {
                let header_size = (u16_at(self.data, header)? >> 12) as usize * 4;
                (
                    header + header_size,
                    u32_at(self.data, header + 4)? as usize,
                )
            }
            _ => bail!("unknown method header {first_byte:#x}"),
        };
        ensure!(code + len <= self.data.len(), "method body out of range");
        Ok((code, len))
    }
}

impl Tables {
    fn parse(data: &[u8], stream: usize) -> Result<Self> {
        let heaps = *data.get(stream + 6).context("truncated #~ stream")?;
        let valid =
            u64::from(u32_at(data, stream + 8)?) | u64::from(u32_at(data, stream + 12)?) << 32;
        let mut tables = Tables {
            rows: [0; 64],
            offsets: [0; 64],
            row_size: [0; 64],
            wide_string: heaps & 1 != 0,
        };
        let mut at = stream + 24;
        for table in (0..64).filter(|table| valid >> table & 1 != 0) {
            tables.rows[table] = u32_at(data, at)?;
            at += 4;
        }
        let (s, g, b) = (
            tables.str_size(),
            if heaps & 2 != 0 { 4 } else { 2 },
            if heaps & 4 != 0 { 4 } else { 2 },
        );
        let sizes = [
            (MODULE, 2 + s + 3 * g),
            (TYPE_REF, tables.coded(RESOLUTION_SCOPE) + 2 * s),
            (
                TYPE_DEF,
                4 + 2 * s
                    + tables.coded(TYPE_DEF_OR_REF)
                    + tables.index(FIELD)
                    + tables.index(METHOD_DEF),
            ),
            (FIELD_PTR, tables.index(FIELD)),
            (FIELD, 2 + s + b),
            (METHOD_PTR, tables.index(METHOD_DEF)),
            (METHOD_DEF, 8 + s + b + tables.index(PARAM)),
            (PARAM_PTR, tables.index(PARAM)),
            (PARAM, 4 + s),
            (
                INTERFACE_IMPL,
                tables.index(TYPE_DEF) + tables.coded(TYPE_DEF_OR_REF),
            ),
            (MEMBER_REF, tables.coded(MEMBER_REF_PARENT) + s + b),
        ];
        for (table, size) in sizes {
            tables.offsets[table] = at;
            tables.row_size[table] = size;
            at += size * tables.rows[table] as usize;
        }
        ensure!(at <= data.len(), "metadata tables out of range");
        Ok(tables)
    }

    fn str_size(&self) -> usize {
        if self.wide_string { 4 } else { 2 }
    }

    fn index(&self, table: usize) -> usize {
        if self.rows[table] < 1 << 16 { 2 } else { 4 }
    }

    fn coded(&self, tables: &[usize]) -> usize {
        let tag_bits = usize::BITS - (tables.len() - 1).leading_zeros();
        let max = tables.iter().map(|&t| self.rows[t]).max().unwrap_or(0);
        if max < 1 << (16 - tag_bits) { 2 } else { 4 }
    }
}

fn u16_at(data: &[u8], at: usize) -> Result<u16> {
    let bytes = data.get(at..at + 2).context("truncated file")?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..at + 4).context("truncated file")?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Roslyn build of tests/fixtures/patch-target.cs.
    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/patch-target.dll");

    fn patch(image: &mut [u8]) -> Result<Patched> {
        nop_through_call(
            image,
            "Serif.Affinity",
            "Application",
            "OnMainWindowLoaded",
            "OnMainWindowLoaded",
        )
    }

    #[test]
    fn decodes_operand_lengths() {
        assert_eq!(instruction_len(&[0x02]), Some(1));
        assert_eq!(instruction_len(&[0x2C, 0x35]), Some(2));
        assert_eq!(instruction_len(&[0x28, 1, 0, 0, 0x0A]), Some(5));
        assert_eq!(instruction_len(&[0x21, 0, 0, 0, 0, 0, 0, 0, 0]), Some(9));
        assert_eq!(
            instruction_len(&[0x45, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(13)
        );
        assert_eq!(instruction_len(&[0xFE, 0x0C, 1, 0]), Some(4));
        assert_eq!(instruction_len(&[0xFE, 0x16, 1, 0, 0, 0x02]), Some(6));
        assert_eq!(instruction_len(&[0x28, 1]), None);
        assert_eq!(instruction_len(&[0x24]), None);
    }

    #[test]
    fn region_ends_after_the_named_call() {
        // ldarg.0; call A; brfalse.s; ldstr; ret; ldarg.0; ldarg.1; call B; ret
        let code = [
            0x02, 0x28, 1, 0, 0, 0x06, 0x2C, 6, 0x72, 1, 0, 0, 0x70, 0x2A, 0x02, 0x03, 0x28, 2, 0,
            0, 0x0A, 0x2A,
        ];
        let name_of = |token| (token == 0x0A00_0002).then(|| "Base".to_string());
        assert_eq!(call_end(&code, "Base", name_of).unwrap(), Some(21));
        assert_eq!(call_end(&code, "Other", name_of).unwrap(), None);
    }

    #[test]
    fn resolves_member_refs() {
        let assembly = Assembly::parse(FIXTURE).unwrap();
        let (start, len) = assembly
            .method_body("Serif.Affinity", "Application", "OnMainWindowLoaded")
            .unwrap();
        let code = &FIXTURE[start..start + len];
        let end = call_end(code, "WriteLine", |token| {
            (token >> 24 == MEMBER_REF as u32)
                .then(|| assembly.member_name(token))
                .flatten()
        })
        .unwrap();
        assert!(end.is_some());
    }

    #[test]
    fn patches_the_fixture_once() {
        let mut image = FIXTURE.to_vec();
        assert_eq!(patch(&mut image).unwrap(), Patched::Now);
        let changed: Vec<usize> = (0..image.len())
            .filter(|&i| image[i] != FIXTURE[i])
            .collect();
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|&i| image[i] == NOP));
        let patched = image.clone();
        assert_eq!(patch(&mut image).unwrap(), Patched::Already);
        assert_eq!(image, patched);
    }

    /// `AFFINITY_DLL=<Serif.Affinity.dll> cargo test -- --ignored` checks a real build.
    #[test]
    #[ignore]
    fn patches_a_real_build() {
        let path = std::env::var("AFFINITY_DLL").expect("AFFINITY_DLL");
        let original = std::fs::read(path).unwrap();
        let mut image = original.clone();
        assert_eq!(patch(&mut image).unwrap(), Patched::Now);
        let changed: Vec<usize> = (0..image.len())
            .filter(|&i| image[i] != original[i])
            .collect();
        assert!(changed.iter().all(|&i| image[i] == NOP));
        println!("{} bytes NOPed at {:#x}", changed.len(), changed[0]);
    }

    #[test]
    fn rejects_other_files() {
        assert!(patch(&mut b"not a pe".to_vec()).is_err());
        let mut image = FIXTURE.to_vec();
        assert!(nop_through_call(&mut image, "Serif.Affinity", "Missing", "X", "Y").is_err());
    }
}
