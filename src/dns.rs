//! Just enough DNS wire format for multicast DNS service discovery.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
pub const TYPE_ANY: u16 = 255;
pub const CLASS_IN: u16 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    /// The "unicast response requested" bit.
    pub unicast: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RData {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Ptr(String),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Txt(Vec<Vec<u8>>),
    Other(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub name: String,
    pub cache_flush: bool,
    pub ttl: u32,
    pub data: RData,
}

impl Record {
    pub fn rtype(&self) -> u16 {
        match self.data {
            RData::A(_) => TYPE_A,
            RData::Aaaa(_) => TYPE_AAAA,
            RData::Ptr(_) => TYPE_PTR,
            RData::Srv { .. } => TYPE_SRV,
            RData::Txt(_) => TYPE_TXT,
            RData::Other(_) => 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Message {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authorities: Vec<Record>,
    pub additionals: Vec<Record>,
}

pub const FLAG_RESPONSE: u16 = 0x8000;
pub const FLAG_AUTHORITATIVE: u16 = 0x0400;

impl Message {
    pub fn is_response(&self) -> bool {
        self.flags & FLAG_RESPONSE != 0
    }

    pub fn query(questions: Vec<Question>) -> Message {
        Message {
            questions,
            ..Default::default()
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.flags.to_be_bytes());
        for n in [
            self.questions.len(),
            self.answers.len(),
            self.authorities.len(),
            self.additionals.len(),
        ] {
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        let mut names: HashMap<String, usize> = HashMap::new();
        for q in &self.questions {
            put_name(&mut out, &q.name, &mut names);
            out.extend_from_slice(&q.qtype.to_be_bytes());
            let class = CLASS_IN | if q.unicast { 0x8000 } else { 0 };
            out.extend_from_slice(&class.to_be_bytes());
        }
        for r in self
            .answers
            .iter()
            .chain(&self.authorities)
            .chain(&self.additionals)
        {
            put_name(&mut out, &r.name, &mut names);
            out.extend_from_slice(&r.rtype().to_be_bytes());
            let class = CLASS_IN | if r.cache_flush { 0x8000 } else { 0 };
            out.extend_from_slice(&class.to_be_bytes());
            out.extend_from_slice(&r.ttl.to_be_bytes());
            let len_at = out.len();
            out.extend_from_slice(&[0, 0]);
            match &r.data {
                RData::A(a) => out.extend_from_slice(&a.octets()),
                RData::Aaaa(a) => out.extend_from_slice(&a.octets()),
                RData::Ptr(n) => put_name(&mut out, n, &mut names),
                RData::Srv {
                    priority,
                    weight,
                    port,
                    target,
                } => {
                    out.extend_from_slice(&priority.to_be_bytes());
                    out.extend_from_slice(&weight.to_be_bytes());
                    out.extend_from_slice(&port.to_be_bytes());
                    // SRV targets are not compressed in mDNS
                    put_name(&mut out, target, &mut HashMap::new());
                }
                RData::Txt(strings) => {
                    if strings.is_empty() {
                        out.push(0);
                    }
                    for s in strings {
                        out.push(s.len().min(255) as u8);
                        out.extend_from_slice(&s[..s.len().min(255)]);
                    }
                }
                RData::Other(b) => out.extend_from_slice(b),
            }
            let len = (out.len() - len_at - 2) as u16;
            out[len_at..len_at + 2].copy_from_slice(&len.to_be_bytes());
        }
        out
    }

    pub fn parse(buf: &[u8]) -> Result<Message, String> {
        if buf.len() < 12 {
            return Err("short packet".into());
        }
        let id = u16::from_be_bytes([buf[0], buf[1]]);
        let flags = u16::from_be_bytes([buf[2], buf[3]]);
        let qd = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        let an = u16::from_be_bytes([buf[6], buf[7]]) as usize;
        let ns = u16::from_be_bytes([buf[8], buf[9]]) as usize;
        let ar = u16::from_be_bytes([buf[10], buf[11]]) as usize;
        let mut pos = 12;
        let mut m = Message {
            id,
            flags,
            ..Default::default()
        };
        for _ in 0..qd {
            let name = get_name(buf, &mut pos)?;
            let qtype = get_u16(buf, &mut pos)?;
            let class = get_u16(buf, &mut pos)?;
            m.questions.push(Question {
                name,
                qtype,
                unicast: class & 0x8000 != 0,
            });
        }
        for (count, which) in [(an, 0), (ns, 1), (ar, 2)] {
            for _ in 0..count {
                let r = get_record(buf, &mut pos)?;
                match which {
                    0 => m.answers.push(r),
                    1 => m.authorities.push(r),
                    _ => m.additionals.push(r),
                }
            }
        }
        Ok(m)
    }
}

fn put_name(out: &mut Vec<u8>, name: &str, names: &mut HashMap<String, usize>) {
    let name = name.trim_end_matches('.');
    if name.is_empty() {
        out.push(0);
        return;
    }
    let labels: Vec<&str> = name.split('.').collect();
    for i in 0..labels.len() {
        let suffix = labels[i..].join(".").to_ascii_lowercase();
        if let Some(&off) = names.get(&suffix) {
            out.extend_from_slice(&(0xC000u16 | off as u16).to_be_bytes());
            return;
        }
        if out.len() < 0x3FFF {
            names.insert(suffix, out.len());
        }
        let l = labels[i].as_bytes();
        out.push(l.len().min(63) as u8);
        out.extend_from_slice(&l[..l.len().min(63)]);
    }
    out.push(0);
}

fn get_u16(buf: &[u8], pos: &mut usize) -> Result<u16, String> {
    if *pos + 2 > buf.len() {
        return Err("truncated".into());
    }
    let v = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

fn get_u32(buf: &[u8], pos: &mut usize) -> Result<u32, String> {
    if *pos + 4 > buf.len() {
        return Err("truncated".into());
    }
    let v = u32::from_be_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos += 4;
    Ok(v)
}

fn get_name(buf: &[u8], pos: &mut usize) -> Result<String, String> {
    let mut labels: Vec<String> = vec![];
    let mut p = *pos;
    let mut jumped = false;
    let mut hops = 0;
    loop {
        let len = *buf.get(p).ok_or("truncated name")? as usize;
        if len == 0 {
            p += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            let b2 = *buf.get(p + 1).ok_or("truncated pointer")? as usize;
            let off = ((len & 0x3F) << 8) | b2;
            if !jumped {
                *pos = p + 2;
                jumped = true;
            }
            hops += 1;
            if hops > 32 || off >= buf.len() {
                return Err("bad compression pointer".into());
            }
            p = off;
            continue;
        }
        if len > 63 {
            return Err("bad label".into());
        }
        let end = p + 1 + len;
        if end > buf.len() {
            return Err("truncated label".into());
        }
        labels.push(String::from_utf8_lossy(&buf[p + 1..end]).to_string());
        p = end;
    }
    if !jumped {
        *pos = p;
    }
    Ok(labels.join("."))
}

fn get_record(buf: &[u8], pos: &mut usize) -> Result<Record, String> {
    let name = get_name(buf, pos)?;
    let rtype = get_u16(buf, pos)?;
    let class = get_u16(buf, pos)?;
    let ttl = get_u32(buf, pos)?;
    let rdlen = get_u16(buf, pos)? as usize;
    let end = *pos + rdlen;
    if end > buf.len() {
        return Err("truncated rdata".into());
    }
    let data = match rtype {
        TYPE_A if rdlen == 4 => RData::A(Ipv4Addr::new(
            buf[*pos],
            buf[*pos + 1],
            buf[*pos + 2],
            buf[*pos + 3],
        )),
        TYPE_AAAA if rdlen == 16 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&buf[*pos..end]);
            RData::Aaaa(Ipv6Addr::from(o))
        }
        TYPE_PTR => {
            let mut p = *pos;
            RData::Ptr(get_name(buf, &mut p)?)
        }
        TYPE_SRV if rdlen >= 7 => {
            let mut p = *pos;
            let priority = get_u16(buf, &mut p)?;
            let weight = get_u16(buf, &mut p)?;
            let port = get_u16(buf, &mut p)?;
            let target = get_name(buf, &mut p)?;
            RData::Srv {
                priority,
                weight,
                port,
                target,
            }
        }
        TYPE_TXT => {
            let mut strings = vec![];
            let mut p = *pos;
            while p < end {
                let l = buf[p] as usize;
                if p + 1 + l > end {
                    return Err("bad txt".into());
                }
                if l > 0 {
                    strings.push(buf[p + 1..p + 1 + l].to_vec());
                }
                p += 1 + l;
            }
            RData::Txt(strings)
        }
        _ => RData::Other(buf[*pos..end].to_vec()),
    };
    *pos = end;
    Ok(Record {
        name,
        cache_flush: class & 0x8000 != 0,
        ttl,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_with_compression() {
        let m = Message {
            id: 0,
            flags: FLAG_RESPONSE | FLAG_AUTHORITATIVE,
            questions: vec![Question {
                name: "_cache._tcp.local".into(),
                qtype: TYPE_PTR,
                unicast: true,
            }],
            answers: vec![Record {
                name: "_cache._tcp.local".into(),
                cache_flush: false,
                ttl: 120,
                data: RData::Ptr("Ubique-1A2B._cache._tcp.local".into()),
            }],
            authorities: vec![],
            additionals: vec![
                Record {
                    name: "Ubique-1A2B._cache._tcp.local".into(),
                    cache_flush: true,
                    ttl: 120,
                    data: RData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 27500,
                        target: "ubique-1a2b.local".into(),
                    },
                },
                Record {
                    name: "Ubique-1A2B._cache._tcp.local".into(),
                    cache_flush: true,
                    ttl: 120,
                    data: RData::Txt(vec![]),
                },
                Record {
                    name: "ubique-1a2b.local".into(),
                    cache_flush: true,
                    ttl: 120,
                    data: RData::A(Ipv4Addr::new(192, 0, 2, 7)),
                },
            ],
        };
        let bytes = m.encode();
        let back = Message::parse(&bytes).unwrap();
        assert_eq!(back, m);
        // the repeated suffixes were compressed
        assert!(bytes.len() < 200);
    }

    #[test]
    fn rejects_garbage_and_loops() {
        assert!(Message::parse(&[1, 2, 3]).is_err());
        // a question whose name is a pointer to itself
        let mut p = vec![0u8; 12];
        p[5] = 1;
        p.extend_from_slice(&[0xC0, 12, 0, 12, 0, 1]);
        assert!(Message::parse(&p).is_err());
    }
}
