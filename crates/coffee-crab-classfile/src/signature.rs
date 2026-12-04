//! Field/method descriptors and generic signatures (JVMS 4.3, 4.7.9.1).

use anyhow::{bail, Result};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SigType {
    /// One of B C D F I J S Z V.
    Prim(u8),
    Class(ClassTypeSig),
    TypeVar(Box<str>),
    Array(Box<SigType>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClassTypeSig {
    /// Binary name, '/' separated, '$' for nesting (e.g. `java/util/Map$Entry`).
    pub name: Box<str>,
    pub args: Vec<TypeArg>,
    pub outer: Option<Box<ClassTypeSig>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeArg {
    Any,
    Exact(SigType),
    Extends(SigType),
    Super(SigType),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeParamSig {
    pub name: Box<str>,
    /// Class bound (may be absent when only interface bounds exist) followed by interface bounds.
    pub bounds: Vec<SigType>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSig {
    pub type_params: Vec<TypeParamSig>,
    pub superclass: Option<ClassTypeSig>,
    pub interfaces: Vec<ClassTypeSig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSig {
    pub type_params: Vec<TypeParamSig>,
    pub params: Vec<SigType>,
    pub ret: SigType,
    pub throws: Vec<SigType>,
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, c: u8) -> Result<()> {
        if !self.eat(c) {
            bail!("expected '{}' at {} in {}", c as char, self.i, String::from_utf8_lossy(self.s));
        }
        Ok(())
    }
    fn ident(&mut self) -> Result<&'a str> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if matches!(c, b'.' | b';' | b'[' | b'/' | b'<' | b'>' | b':') {
                break;
            }
            self.i += 1;
        }
        if start == self.i {
            bail!("expected identifier at {}", self.i);
        }
        Ok(std::str::from_utf8(&self.s[start..self.i])?)
    }

    fn java_type(&mut self) -> Result<SigType> {
        match self.peek() {
            Some(c @ (b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b'V')) => {
                self.i += 1;
                Ok(SigType::Prim(c))
            }
            _ => self.ref_type(),
        }
    }

    fn ref_type(&mut self) -> Result<SigType> {
        match self.peek() {
            Some(b'L') => Ok(SigType::Class(self.class_type()?)),
            Some(b'T') => {
                self.i += 1;
                let n = self.ident()?;
                self.expect(b';')?;
                Ok(SigType::TypeVar(n.into()))
            }
            Some(b'[') => {
                self.i += 1;
                Ok(SigType::Array(Box::new(self.java_type()?)))
            }
            _ => bail!("bad type at {} in {}", self.i, String::from_utf8_lossy(self.s)),
        }
    }

    fn class_type(&mut self) -> Result<ClassTypeSig> {
        self.expect(b'L')?;
        let mut name = String::new();
        // package specifier + first simple name
        loop {
            let id = self.ident()?;
            name.push_str(id);
            if self.eat(b'/') {
                name.push('/');
            } else {
                break;
            }
        }
        let mut cur = ClassTypeSig { name: name.clone().into(), args: self.type_args()?, outer: None };
        while self.eat(b'.') {
            let id = self.ident()?;
            name.push('$');
            name.push_str(id);
            let args = self.type_args()?;
            cur = ClassTypeSig { name: name.clone().into(), args, outer: Some(Box::new(cur)) };
        }
        self.expect(b';')?;
        Ok(cur)
    }

    fn type_args(&mut self) -> Result<Vec<TypeArg>> {
        let mut out = Vec::new();
        if !self.eat(b'<') {
            return Ok(out);
        }
        while !self.eat(b'>') {
            let a = match self.peek() {
                Some(b'*') => {
                    self.i += 1;
                    TypeArg::Any
                }
                Some(b'+') => {
                    self.i += 1;
                    TypeArg::Extends(self.ref_type()?)
                }
                Some(b'-') => {
                    self.i += 1;
                    TypeArg::Super(self.ref_type()?)
                }
                _ => TypeArg::Exact(self.ref_type()?),
            };
            out.push(a);
        }
        Ok(out)
    }

    fn type_params(&mut self) -> Result<Vec<TypeParamSig>> {
        let mut out = Vec::new();
        if !self.eat(b'<') {
            return Ok(out);
        }
        while !self.eat(b'>') {
            let name = self.ident()?;
            let mut bounds = Vec::new();
            self.expect(b':')?;
            if !matches!(self.peek(), Some(b':')) {
                bounds.push(self.ref_type()?);
            }
            while self.eat(b':') {
                bounds.push(self.ref_type()?);
            }
            out.push(TypeParamSig { name: name.into(), bounds });
        }
        Ok(out)
    }
}

pub fn parse_field_type(s: &str) -> Result<SigType> {
    let mut p = P { s: s.as_bytes(), i: 0 };
    p.java_type()
}

pub fn parse_class_sig(s: &str) -> Result<ClassSig> {
    let mut p = P { s: s.as_bytes(), i: 0 };
    let type_params = p.type_params()?;
    let superclass = Some(p.class_type()?);
    let mut interfaces = Vec::new();
    while p.peek().is_some() {
        interfaces.push(p.class_type()?);
    }
    Ok(ClassSig { type_params, superclass, interfaces })
}

/// Parses a method descriptor or generic method signature.
pub fn parse_method_sig(s: &str) -> Result<MethodSig> {
    let mut p = P { s: s.as_bytes(), i: 0 };
    let type_params = p.type_params()?;
    p.expect(b'(')?;
    let mut params = Vec::new();
    while !p.eat(b')') {
        params.push(p.java_type()?);
    }
    let ret = p.java_type()?;
    let mut throws = Vec::new();
    while p.eat(b'^') {
        throws.push(p.ref_type()?);
    }
    Ok(MethodSig { type_params, params, ret, throws })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_signatures() {
        let m = parse_method_sig("<T:Ljava/lang/Object;>(Ljava/util/List<+TT;>;[I)Ljava/util/Map$Entry<TT;*>;^TE;").unwrap();
        assert_eq!(m.type_params.len(), 1);
        assert_eq!(m.params.len(), 2);
        let c = parse_class_sig("<K:Ljava/lang/Object;V:Ljava/lang/Object;>Ljava/util/AbstractMap<TK;TV;>;Ljava/util/Map<TK;TV;>;").unwrap();
        assert_eq!(c.type_params.len(), 2);
        assert_eq!(c.interfaces.len(), 1);
        let n = parse_field_type("Lcom/Outer<TT;>.Inner<TU;>;").unwrap();
        match n {
            SigType::Class(c) => {
                assert_eq!(&*c.name, "com/Outer$Inner");
                assert_eq!(&*c.outer.unwrap().name, "com/Outer");
            }
            _ => panic!(),
        }
        // interface-only bound
        let c = parse_class_sig("<T::Ljava/lang/Comparable<TT;>;>Ljava/lang/Object;").unwrap();
        assert_eq!(c.type_params[0].bounds.len(), 1);
    }
}
