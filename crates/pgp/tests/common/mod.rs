use engine::Address;
use mail_mime::Draft;
use mail_pgp::{Fingerprint, Result, SecretKeyStore};

/// Stands in for the encrypted store.
#[derive(Default)]
pub struct MemoryStore(pub Vec<(Fingerprint, Vec<u8>)>);

impl SecretKeyStore for MemoryStore {
    fn save_secret_key(&mut self, fingerprint: &Fingerprint, key: Vec<u8>) -> Result<()> {
        self.0.retain(|(known, _)| known != fingerprint);
        self.0.push((fingerprint.clone(), key));
        Ok(())
    }

    fn secret_keys(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self.0.iter().map(|(_, key)| key.clone()).collect())
    }
}

pub fn address(name: &str, email: &str) -> Address {
    Address {
        name: Some(name.to_owned()),
        email: email.to_owned(),
    }
}

pub fn draft(from: Address, to: Address) -> Draft {
    Draft {
        from,
        to: vec![to],
        cc: Vec::new(),
        subject: "Plans".into(),
        text: "Meet at noon.\n".into(),
        signature: String::new(),
        quoted: String::new(),
        in_reply_to: None,
        references: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    }
}
