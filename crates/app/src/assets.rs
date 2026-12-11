use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    MailIcons,
    [
        Send,
        FilePen,
        Archive,
        Trash,
        FileText,
        Reply,
        ReplyAll,
        Forward,
        Paperclip,
        SquarePen,
        Lock,
        LockOpen,
        ShieldCheck,
        ShieldAlert,
        ShieldQuestionMark,
        ImageOff,
        Flag,
        MailOpen,
        OctagonAlert
    ]
);

/// GPUI Kit's component icons plus the mailbox, toolbar and trust icons the app uses.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match MailIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(MailIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_mailbox_icons() {
        assert!(AppAssets.load("icons/trash.svg").unwrap().is_some());
    }

    #[test]
    fn loads_trust_icons() {
        assert!(AppAssets.load("icons/shield-check.svg").unwrap().is_some());
    }

    #[test]
    fn falls_back_to_component_icons() {
        assert!(AppAssets.load("icons/inbox.svg").unwrap().is_some());
    }
}
