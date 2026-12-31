//! The phone's contacts: reading vCards and finding people by number.

use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Default, Debug)]
pub struct Contact {
    pub name: String,
    pub numbers: Vec<String>,
    pub emails: Vec<String>,
    pub photo: Option<Vec<u8>>,
}

#[derive(Default)]
pub struct ContactBook {
    pub people: BTreeMap<String, Contact>,
    by_number: HashMap<String, String>,
}

impl ContactBook {
    pub fn set(&mut self, id: &str, contact: Option<Contact>) {
        self.by_number.retain(|_, owner| owner != id);
        self.people.remove(id);
        if let Some(contact) = contact {
            for key in contact.numbers.iter().filter_map(|n| number_key(n)) {
                self.by_number.insert(key, id.into());
            }
            self.people.insert(id.into(), contact);
        }
    }

    pub fn find(&self, number: &str) -> Option<&Contact> {
        self.people.get(self.by_number.get(&number_key(number)?)?)
    }

    pub fn sorted(&self) -> Vec<(&String, &Contact)> {
        let mut list: Vec<_> = self.people.iter().collect();
        list.sort_by_cached_key(|(_, c)| c.name.to_lowercase());
        list
    }
}

/// Numbers match on their last ten digits, however they're written. Sender
/// names such as "AX-HDFCBK" have no key.
pub fn number_key(number: &str) -> Option<String> {
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let visible = number.chars().filter(|c| !c.is_whitespace()).count();
    if digits.is_empty() || digits.len() * 2 < visible {
        return None;
    }
    Some(digits[digits.len().saturating_sub(10)..].to_string())
}

pub struct Card {
    pub contact: Contact,
    /// Call-history entries carry a time and direction here.
    pub call: Option<(String, String)>,
}

/// Reads the parts Nearo shows from vCard 2.1, 3.0 or 4.0.
pub fn parse(text: &str) -> Card {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        match raw.chars().next() {
            Some(' ' | '\t') if !lines.is_empty() => lines.last_mut().unwrap().push_str(&raw[1..]),
            Some(_) => {
                // Quoted-printable values continue after a trailing "=".
                if let Some(last) = lines.last_mut().filter(|l| l.ends_with('=') && l.to_uppercase().contains("QUOTED-PRINTABLE")) {
                    last.pop();
                    last.push_str(raw);
                } else {
                    lines.push(raw.into());
                }
            }
            None => {}
        }
    }
    let (mut formatted, mut structured, mut organization) = (None, None, None);
    let mut contact = Contact::default();
    let mut call = None;
    for line in &lines {
        let Some((head, value)) = line.split_once(':') else { continue };
        let mut parts = head.split(';');
        let property = parts.next().unwrap_or("").rsplit('.').next().unwrap_or("").to_uppercase();
        let parameters: Vec<String> = parts.map(str::to_uppercase).collect();
        let quoted = parameters.iter().any(|p| p == "QUOTED-PRINTABLE" || p.ends_with("=QUOTED-PRINTABLE"));
        let decoded = if quoted { quoted_printable(value) } else { value.to_string() };
        match property.as_str() {
            "FN" => formatted = Some(unescape(&decoded)),
            "N" => {
                let fields: Vec<&str> = decoded.split(';').collect();
                let name = [fields.get(1), fields.first()].into_iter().flatten().filter(|s| !s.is_empty()).copied();
                structured = Some(unescape(&name.collect::<Vec<_>>().join(" ")));
            }
            "ORG" => organization = decoded.split(';').next().map(unescape),
            "TEL" => add(&mut contact.numbers, decoded.strip_prefix("tel:").unwrap_or(&decoded)),
            "EMAIL" => add(&mut contact.emails, decoded.strip_prefix("mailto:").unwrap_or(&decoded)),
            "PHOTO" => contact.photo = base64(value),
            "X-IRMC-CALL-DATETIME" => {
                let kind = parameters.iter().map(|p| p.trim_start_matches("TYPE=")).find(|p| matches!(*p, "MISSED" | "RECEIVED" | "DIALED"));
                call = kind.map(|k| (k.to_string(), decoded.trim().to_string()));
            }
            _ => {}
        }
    }
    let names = [formatted, structured, organization];
    contact.name = names.into_iter().flatten().map(|n| n.trim().to_string()).find(|n| !n.is_empty()).unwrap_or_default();
    Card { contact, call }
}

fn add(list: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !list.iter().any(|v| v == value) {
        list.push(value.into());
    }
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            },
            _ => out.push(c),
        }
    }
    out
}

fn quoted_printable(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let code = (bytes[index] == b'=').then(|| bytes.get(index + 1..index + 3)).flatten();
        match code.and_then(|c| std::str::from_utf8(c).ok()).and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Base64 with stray line breaks, or a data: URI.
pub fn base64(value: &str) -> Option<Vec<u8>> {
    use ::base64::Engine;
    let value = if value.starts_with("data:") { value.split_once(',')?.1 } else { value };
    let clean: String = value.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/')).collect();
    ::base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean).ok().filter(|b| !b.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_however_they_are_written() {
        let mut book = ContactBook::default();
        book.set("1", Some(Contact { name: "Mira".into(), numbers: vec!["+91 98765 43210".into()], ..Default::default() }));
        assert_eq!(book.find("098765-43210").unwrap().name, "Mira");
        assert_eq!(number_key("AX-HDFCBK"), None);
        assert_eq!(number_key("121"), Some("121".into()));
        book.set("1", None);
        assert!(book.find("9876543210").is_none());
    }

    #[test]
    fn reads_what_android_writes() {
        let card = parse("BEGIN:VCARD\r\nVERSION:2.1\r\nN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=C3=9Cmit;Ay=\r\n=C5=9Fe;;;\r\nTEL;CELL:+90 555 000 00 00\r\nEMAIL;HOME:a@example.org\r\nPHOTO;ENCODING=BASE64;JPEG:aGVs\r\n bG8=\r\n\r\nEND:VCARD\r\n");
        assert_eq!(card.contact.name, "Ayşe Ümit");
        assert_eq!(card.contact.numbers, ["+90 555 000 00 00"]);
        assert_eq!(card.contact.photo.as_deref(), Some(&b"hello"[..]));
    }

    #[test]
    fn reads_call_history_entries() {
        let card = parse("BEGIN:VCARD\nVERSION:3.0\nFN:Theo\\, Jr\nTEL:01711\nX-IRMC-CALL-DATETIME;TYPE=MISSED:20261220T101500\nEND:VCARD");
        assert_eq!(card.contact.name, "Theo, Jr");
        assert_eq!(card.call, Some(("MISSED".into(), "20261220T101500".into())));
    }
}
