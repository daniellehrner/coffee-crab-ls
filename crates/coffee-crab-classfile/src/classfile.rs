//! Class file parser (only what a language server needs: no code attributes).

use anyhow::{bail, Context, Result};

pub mod acc {
    pub const PUBLIC: u16 = 0x0001;
    pub const PRIVATE: u16 = 0x0002;
    pub const PROTECTED: u16 = 0x0004;
    pub const STATIC: u16 = 0x0008;
    pub const FINAL: u16 = 0x0010;
    pub const SYNCHRONIZED: u16 = 0x0020;
    pub const BRIDGE: u16 = 0x0040;
    pub const VARARGS: u16 = 0x0080;
    pub const NATIVE: u16 = 0x0100;
    pub const INTERFACE: u16 = 0x0200;
    pub const ABSTRACT: u16 = 0x0400;
    pub const SYNTHETIC: u16 = 0x1000;
    pub const ANNOTATION: u16 = 0x2000;
    pub const ENUM: u16 = 0x4000;
    pub const MODULE: u16 = 0x8000;
}

#[derive(Clone, Debug, Default)]
pub struct ClassFile {
    pub access: u16,
    pub major: u16,
    /// Binary name with '/' (e.g. `java/util/Map$Entry`).
    pub name: String,
    pub super_name: Option<String>,
    pub interfaces: Vec<String>,
    pub signature: Option<String>,
    pub fields: Vec<FieldInfo>,
    pub methods: Vec<MethodInfo>,
    pub inner_classes: Vec<InnerClass>,
    pub permitted_subclasses: Vec<String>,
    pub record_components: Vec<RecordComponent>,
    pub deprecated: bool,
    pub source_file: Option<String>,
    pub is_record: bool,
}

#[derive(Clone, Debug)]
pub struct FieldInfo {
    pub access: u16,
    pub name: String,
    pub descriptor: String,
    pub signature: Option<String>,
    pub deprecated: bool,
    pub constant: Option<Constant>,
}

#[derive(Clone, Debug)]
pub enum Constant {
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    String(String),
}

#[derive(Clone, Debug)]
pub struct MethodInfo {
    pub access: u16,
    pub name: String,
    pub descriptor: String,
    pub signature: Option<String>,
    pub exceptions: Vec<String>,
    pub param_names: Vec<String>,
    pub deprecated: bool,
    pub has_annotation_default: bool,
}

#[derive(Clone, Debug)]
pub struct InnerClass {
    pub inner: String,
    pub outer: Option<String>,
    pub simple_name: Option<String>,
    pub access: u16,
}

#[derive(Clone, Debug)]
pub struct RecordComponent {
    pub name: String,
    pub descriptor: String,
    pub signature: Option<String>,
}

enum Cp {
    Utf8(String),
    Int(i32),
    Float(f32),
    Long(i64),
    Double(f64),
    Class(u16),
    Str(u16),
    Other,
    Unusable,
}

struct R<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> R<'a> {
    fn u8(&mut self) -> Result<u8> {
        let v = *self.b.get(self.i).context("eof")?;
        self.i += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16> {
        if self.i + 2 > self.b.len() {
            bail!("eof");
        }
        let v = u16::from_be_bytes([self.b[self.i], self.b[self.i + 1]]);
        self.i += 2;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32> {
        if self.i + 4 > self.b.len() {
            bail!("eof");
        }
        let v = u32::from_be_bytes(self.b[self.i..self.i + 4].try_into().unwrap());
        self.i += 4;
        Ok(v)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.i + n > self.b.len() {
            bail!("eof");
        }
        let v = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(v)
    }
}

/// Decodes "modified UTF-8".
fn mutf8(b: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(b) {
        if !b.contains(&0xC0) && !b.contains(&0xED) {
            return s.to_string();
        }
    }
    let mut units: Vec<u16> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c & 0x80 == 0 {
            units.push(c as u16);
            i += 1;
        } else if c & 0xE0 == 0xC0 && i + 1 < b.len() {
            units.push((((c & 0x1F) as u16) << 6) | (b[i + 1] & 0x3F) as u16);
            i += 2;
        } else if i + 2 < b.len() {
            units.push((((c & 0x0F) as u16) << 12) | (((b[i + 1] & 0x3F) as u16) << 6) | (b[i + 2] & 0x3F) as u16);
            i += 3;
        } else {
            break;
        }
    }
    String::from_utf16_lossy(&units)
}

pub fn parse(bytes: &[u8]) -> Result<ClassFile> {
    let mut r = R { b: bytes, i: 0 };
    if r.u32()? != 0xCAFEBABE {
        bail!("not a class file");
    }
    let _minor = r.u16()?;
    let major = r.u16()?;
    let n = r.u16()? as usize;
    let mut cp: Vec<Cp> = Vec::with_capacity(n);
    cp.push(Cp::Unusable);
    while cp.len() < n {
        let tag = r.u8()?;
        match tag {
            1 => {
                let len = r.u16()? as usize;
                cp.push(Cp::Utf8(mutf8(r.bytes(len)?)));
            }
            3 => cp.push(Cp::Int(r.u32()? as i32)),
            4 => cp.push(Cp::Float(f32::from_bits(r.u32()?))),
            5 => {
                let hi = r.u32()? as u64;
                let lo = r.u32()? as u64;
                cp.push(Cp::Long(((hi << 32) | lo) as i64));
                cp.push(Cp::Unusable);
            }
            6 => {
                let hi = r.u32()? as u64;
                let lo = r.u32()? as u64;
                cp.push(Cp::Double(f64::from_bits((hi << 32) | lo)));
                cp.push(Cp::Unusable);
            }
            7 => cp.push(Cp::Class(r.u16()?)),
            8 => cp.push(Cp::Str(r.u16()?)),
            9 | 10 | 11 | 12 | 17 | 18 => {
                r.u32()?;
                cp.push(Cp::Other);
            }
            15 => {
                r.bytes(3)?;
                cp.push(Cp::Other);
            }
            16 | 19 | 20 => {
                r.u16()?;
                cp.push(Cp::Other);
            }
            t => bail!("bad constant pool tag {t}"),
        }
    }
    let utf8 = |i: u16| -> Result<&str> {
        match cp.get(i as usize) {
            Some(Cp::Utf8(s)) => Ok(s.as_str()),
            _ => bail!("bad utf8 index {i}"),
        }
    };
    let class_name = |i: u16| -> Result<&str> {
        match cp.get(i as usize) {
            Some(Cp::Class(n)) => utf8(*n),
            _ => bail!("bad class index {i}"),
        }
    };
    let mut cf = ClassFile { major, ..Default::default() };
    cf.access = r.u16()?;
    cf.name = class_name(r.u16()?)?.to_string();
    let sup = r.u16()?;
    cf.super_name = if sup == 0 { None } else { Some(class_name(sup)?.to_string()) };
    let ni = r.u16()?;
    for _ in 0..ni {
        cf.interfaces.push(class_name(r.u16()?)?.to_string());
    }
    let nf = r.u16()?;
    for _ in 0..nf {
        let access = r.u16()?;
        let name = utf8(r.u16()?)?.to_string();
        let descriptor = utf8(r.u16()?)?.to_string();
        let mut f = FieldInfo { access, name, descriptor, signature: None, deprecated: false, constant: None };
        let na = r.u16()?;
        for _ in 0..na {
            let an = utf8(r.u16()?)?;
            let len = r.u32()? as usize;
            let data = r.bytes(len)?;
            match an {
                "Signature" if len >= 2 => f.signature = Some(utf8(u16::from_be_bytes([data[0], data[1]]))?.to_string()),
                "Deprecated" => f.deprecated = true,
                "RuntimeVisibleAnnotations" => f.deprecated |= has_deprecated_annotation(data, &utf8),
                "ConstantValue" if len >= 2 => {
                    f.constant = match cp.get(u16::from_be_bytes([data[0], data[1]]) as usize) {
                        Some(Cp::Int(v)) => Some(Constant::Int(*v)),
                        Some(Cp::Long(v)) => Some(Constant::Long(*v)),
                        Some(Cp::Float(v)) => Some(Constant::Float(*v)),
                        Some(Cp::Double(v)) => Some(Constant::Double(*v)),
                        Some(Cp::Str(s)) => utf8(*s).ok().map(|s| Constant::String(s.to_string())),
                        _ => None,
                    }
                }
                _ => {}
            }
        }
        cf.fields.push(f);
    }
    let nm = r.u16()?;
    for _ in 0..nm {
        let access = r.u16()?;
        let name = utf8(r.u16()?)?.to_string();
        let descriptor = utf8(r.u16()?)?.to_string();
        let mut m = MethodInfo {
            access,
            name,
            descriptor,
            signature: None,
            exceptions: vec![],
            param_names: vec![],
            deprecated: false,
            has_annotation_default: false,
        };
        let na = r.u16()?;
        for _ in 0..na {
            let an = utf8(r.u16()?)?;
            let len = r.u32()? as usize;
            let data = r.bytes(len)?;
            match an {
                "Signature" if len >= 2 => m.signature = Some(utf8(u16::from_be_bytes([data[0], data[1]]))?.to_string()),
                "Deprecated" => m.deprecated = true,
                "RuntimeVisibleAnnotations" => m.deprecated |= has_deprecated_annotation(data, &utf8),
                "AnnotationDefault" => m.has_annotation_default = true,
                "Exceptions" => {
                    let mut q = R { b: data, i: 0 };
                    let n = q.u16()?;
                    for _ in 0..n {
                        m.exceptions.push(class_name(q.u16()?)?.to_string());
                    }
                }
                "MethodParameters" => {
                    let mut q = R { b: data, i: 0 };
                    let n = q.u8()?;
                    for _ in 0..n {
                        let ni = q.u16()?;
                        q.u16()?;
                        m.param_names.push(if ni == 0 { String::new() } else { utf8(ni)?.to_string() });
                    }
                }
                _ => {}
            }
        }
        cf.methods.push(m);
    }
    let na = r.u16()?;
    for _ in 0..na {
        let an = utf8(r.u16()?)?;
        let len = r.u32()? as usize;
        let data = r.bytes(len)?;
        let mut q = R { b: data, i: 0 };
        match an {
            "Signature" => cf.signature = Some(utf8(q.u16()?)?.to_string()),
            "Deprecated" => cf.deprecated = true,
            "RuntimeVisibleAnnotations" => cf.deprecated |= has_deprecated_annotation(data, &utf8),
            "SourceFile" => cf.source_file = Some(utf8(q.u16()?)?.to_string()),
            "InnerClasses" => {
                let n = q.u16()?;
                for _ in 0..n {
                    let inner = q.u16()?;
                    let outer = q.u16()?;
                    let sname = q.u16()?;
                    let access = q.u16()?;
                    cf.inner_classes.push(InnerClass {
                        inner: class_name(inner)?.to_string(),
                        outer: if outer == 0 { None } else { Some(class_name(outer)?.to_string()) },
                        simple_name: if sname == 0 { None } else { Some(utf8(sname)?.to_string()) },
                        access,
                    });
                }
            }
            "PermittedSubclasses" => {
                let n = q.u16()?;
                for _ in 0..n {
                    cf.permitted_subclasses.push(class_name(q.u16()?)?.to_string());
                }
            }
            "Record" => {
                cf.is_record = true;
                let n = q.u16()?;
                for _ in 0..n {
                    let name = utf8(q.u16()?)?.to_string();
                    let descriptor = utf8(q.u16()?)?.to_string();
                    let mut signature = None;
                    let ana = q.u16()?;
                    for _ in 0..ana {
                        let an2 = utf8(q.u16()?)?;
                        let l2 = q.u32()? as usize;
                        let d2 = q.bytes(l2)?;
                        if an2 == "Signature" && l2 >= 2 {
                            signature = Some(utf8(u16::from_be_bytes([d2[0], d2[1]]))?.to_string());
                        }
                    }
                    cf.record_components.push(RecordComponent { name, descriptor, signature });
                }
            }
            _ => {}
        }
    }
    Ok(cf)
}

/// Scans a RuntimeVisibleAnnotations attribute for `@java.lang.Deprecated` (top-level only).
fn has_deprecated_annotation<'c>(data: &[u8], utf8: &dyn Fn(u16) -> Result<&'c str>) -> bool {
    let mut q = R { b: data, i: 0 };
    let Ok(n) = q.u16() else { return false };
    for _ in 0..n {
        let Ok(t) = q.u16() else { return false };
        if utf8(t).is_ok_and(|s| s == "Ljava/lang/Deprecated;") {
            return true;
        }
        if skip_annotation_pairs(&mut q).is_err() {
            return false;
        }
    }
    false
}

fn skip_annotation_pairs(q: &mut R) -> Result<()> {
    let n = q.u16()?;
    for _ in 0..n {
        q.u16()?;
        skip_element_value(q)?;
    }
    Ok(())
}

fn skip_element_value(q: &mut R) -> Result<()> {
    let tag = q.u8()?;
    match tag {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => {
            q.u16()?;
        }
        b'e' => {
            q.u16()?;
            q.u16()?;
        }
        b'@' => {
            q.u16()?;
            skip_annotation_pairs(q)?;
        }
        b'[' => {
            let n = q.u16()?;
            for _ in 0..n {
                skip_element_value(q)?;
            }
        }
        _ => bail!("bad element value"),
    }
    Ok(())
}
