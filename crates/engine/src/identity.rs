use crate::{Address, Envelope};

/// An address an account sends as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: Option<String>,
    pub email: String,
    pub reply_to: Option<Address>,
    /// Plain text, without the `-- ` separator.
    pub signature: String,
}

impl Identity {
    pub fn address(&self) -> Address {
        Address {
            name: self.name.clone(),
            email: self.email.clone(),
        }
    }
}

/// The identities of one account. There is always at least one, and one is the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identities {
    all: Vec<Identity>,
    default: usize,
}

impl Identities {
    pub fn new(default: Identity) -> Self {
        Self {
            all: vec![default],
            default: 0,
        }
    }

    pub fn add(&mut self, identity: Identity) {
        self.all.push(identity);
    }

    /// Makes the identity with this address the default; `false` if there is none.
    pub fn set_default(&mut self, email: &str) -> bool {
        match self.position(email) {
            Some(index) => {
                self.default = index;
                true
            }
            None => false,
        }
    }

    pub fn default_identity(&self) -> Identity {
        self.all[self.default].clone()
    }

    pub fn all(&self) -> Vec<Identity> {
        self.all.clone()
    }

    /// Removes the identity with this address. The last one, and a missing one, stay; the
    /// default moves to the first identity when it is the one removed.
    pub fn remove(&mut self, email: &str) -> bool {
        let Some(index) = self.position(email).filter(|_| self.all.len() > 1) else {
            return false;
        };
        self.all.remove(index);
        self.default = match self.default {
            d if d == index => 0,
            d if d > index => d - 1,
            d => d,
        };
        true
    }

    /// The identity `original` was sent from or addressed to: the first of its From, To then Cc
    /// addresses that is one of ours, else the default.
    pub fn for_reply(&self, original: &Envelope) -> Identity {
        original
            .from
            .iter()
            .chain(&original.to)
            .chain(&original.cc)
            .find_map(|recipient| self.position(&recipient.email))
            .map_or_else(|| self.default_identity(), |index| self.all[index].clone())
    }

    fn position(&self, email: &str) -> Option<usize> {
        self.all
            .iter()
            .position(|identity| identity.email.eq_ignore_ascii_case(email))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(email: &str, signature: &str) -> Identity {
        Identity {
            name: None,
            email: email.into(),
            reply_to: None,
            signature: signature.into(),
        }
    }

    fn addr(email: &str) -> Address {
        Address {
            name: None,
            email: email.into(),
        }
    }

    fn identities() -> Identities {
        let mut identities = Identities::new(identity("me@example.com", ""));
        identities.add(identity("work@example.org", ""));
        identities
    }

    fn envelope(to: &[&str], cc: &[&str]) -> Envelope {
        Envelope {
            to: to.iter().map(|e| addr(e)).collect(),
            cc: cc.iter().map(|e| addr(e)).collect(),
            ..Envelope::default()
        }
    }

    #[test]
    fn reply_uses_the_identity_the_original_was_sent_to() {
        let identities = identities();
        let original = envelope(&["ann@example.net", "Work@Example.org"], &[]);
        assert_eq!(identities.for_reply(&original).email, "work@example.org");
    }

    #[test]
    fn reply_to_own_message_uses_the_identity_it_was_sent_from() {
        let identities = identities();
        let original = Envelope {
            from: vec![addr("work@example.org")],
            ..envelope(&["client@example.net"], &[])
        };
        assert_eq!(identities.for_reply(&original).email, "work@example.org");
    }

    #[test]
    fn reply_finds_the_identity_in_cc() {
        let identities = identities();
        let original = envelope(&["list@example.net"], &["work@example.org"]);
        assert_eq!(identities.for_reply(&original).email, "work@example.org");
    }

    #[test]
    fn reply_prefers_to_over_cc() {
        let identities = identities();
        let original = envelope(&["me@example.com"], &["work@example.org"]);
        assert_eq!(identities.for_reply(&original).email, "me@example.com");
    }

    #[test]
    fn reply_to_an_unknown_recipient_uses_the_default() {
        let mut identities = identities();
        identities.set_default("work@example.org");
        let original = envelope(&["list@example.net"], &[]);
        assert_eq!(identities.for_reply(&original).email, "work@example.org");
    }

    #[test]
    fn default_starts_as_the_first_identity() {
        assert_eq!(identities().default_identity().email, "me@example.com");
    }

    #[test]
    fn unknown_address_cannot_become_the_default() {
        let mut identities = identities();
        assert!(!identities.set_default("nobody@example.net"));
        assert_eq!(identities.default_identity().email, "me@example.com");
    }

    #[test]
    fn removing_the_default_falls_back_to_the_first() {
        let mut identities = identities();
        identities.set_default("work@example.org");
        assert!(identities.remove("work@example.org"));
        assert_eq!(identities.default_identity().email, "me@example.com");
    }

    #[test]
    fn removing_an_earlier_identity_keeps_the_default() {
        let mut identities = identities();
        identities.set_default("work@example.org");
        assert!(identities.remove("me@example.com"));
        assert_eq!(identities.default_identity().email, "work@example.org");
    }

    #[test]
    fn the_last_identity_cannot_be_removed() {
        let mut identities = Identities::new(identity("me@example.com", ""));
        assert!(!identities.remove("me@example.com"));
        assert_eq!(identities.all().len(), 1);
    }
}
