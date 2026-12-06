use std::cmp::Ordering;
use std::fmt;

pub const NAME_INLINE_BYTES_MAX: usize = 30;

#[derive(Clone)]
pub enum Name {
    Inline { length: u8, bytes: [u8; NAME_INLINE_BYTES_MAX] },
    Heap(Box<str>),
}

impl Name {
    pub fn new(text: &str) -> Name {
        if text.len() > NAME_INLINE_BYTES_MAX {
            return Name::Heap(Box::from(text));
        }
        let mut bytes = [0u8; NAME_INLINE_BYTES_MAX];
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Name::Inline {
            length: text.len() as u8,
            bytes,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Name::Inline { length, bytes } => {
                let used = &bytes[..usize::from(*length)];
                debug_assert!(std::str::from_utf8(used).is_ok());
                unsafe { std::str::from_utf8_unchecked(used) }
            }
            Name::Heap(text) => text,
        }
    }
}

impl std::ops::Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Name) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Name {}

impl PartialEq<str> for Name {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialOrd for Name {
    fn partial_cmp(&self, other: &Name) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Name {
    fn cmp(&self, other: &Name) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), formatter)
    }
}
