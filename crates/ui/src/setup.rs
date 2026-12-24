//! What a PC and an iPhone need before the first picture, as a list: what is there, what is missing
//! and how to get it. Pure, apart from the two looks at the PC.
use mirror_core::Need;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Done,
    Missing,
    /// Cannot be told before the lines above it are done.
    Waiting,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub mark: Mark,
    pub name: &'static str,
    /// How to get it.
    pub fix: &'static str,
    /// What a click opens.
    pub open: Option<&'static str>,
}

/// What this PC has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pc {
    /// The Apple device service answers.
    pub apple: bool,
    /// None: the video can be decoded. Else what to do about it.
    pub decoder: Option<&'static str>,
}

const APPLE_STORE: &str = "ms-windows-store://search/?query=Apple%20Devices";
const HEVC_STORE: &str = "ms-windows-store://search/?query=HEVC%20Video%20Extensions";

/// The iPhone's lines, in the order the connection meets them.
const PHONE: [(Need, &str, &str); 5] = [
    (Need::Phone, "iPhone found", "Plug it in with a cable and unlock it."),
    (Need::Trust, "iPhone trusts this PC", "Unlock it, tap Trust and enter the passcode."),
    (Need::Ios, "iOS 27 or newer", "Update it: Settings > General > Software Update."),
    (Need::DeveloperMode, "Developer Mode on", "Settings > Privacy & Security > Developer Mode. The iPhone restarts."),
    (Need::Image, "iPhone prepared", "Unlock it and check the Internet connection."),
];

/// The list, if there is something to set up. `need` is what the connection last stopped at;
/// `new` says that no iPhone has ever been connected.
pub fn rows(pc: Pc, need: Option<Need>, new: bool) -> Option<Vec<Row>> {
    let pc_ready = pc.apple && pc.decoder.is_none();
    // A known user whose phone is only away gets the usual card.
    if pc_ready && (need == Some(Need::Other) || !new && matches!(need, None | Some(Need::Phone))) {
        return None;
    }
    let row = |missing: bool, name, fix, open| Row { mark: if missing { Mark::Missing } else { Mark::Done }, name, fix, open };
    let apple = !pc.apple || need == Some(Need::Service);
    let mut out = vec![
        row(apple, "Apple Devices app", "Install it from the Microsoft Store and open it once.", Some(APPLE_STORE)),
        row(pc.decoder.is_some(), "Video decoder", pc.decoder.unwrap_or_default(), Some(HEVC_STORE)),
    ];
    let at = PHONE.iter().position(|p| Some(p.0) == need).unwrap_or(0);
    out.extend(PHONE.iter().enumerate().map(|(i, &(_, name, fix))| {
        let mark = match i.cmp(&at) {
            _ if apple => Mark::Waiting,
            std::cmp::Ordering::Less => Mark::Done,
            std::cmp::Ordering::Equal => Mark::Missing,
            std::cmp::Ordering::Greater => Mark::Waiting,
        };
        Row { mark, name, fix, open: None }
    }));
    Some(out)
}

/// The Apple Devices app's service (usbmuxd) listens on this port.
pub fn apple_service() -> bool {
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], 27015));
    std::net::TcpStream::connect_timeout(&at, std::time::Duration::from_millis(200)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: Pc = Pc { apple: true, decoder: None };

    fn marks(rows: &[Row]) -> String {
        rows.iter().map(|r| match r.mark { Mark::Done => 'y', Mark::Missing => 'n', Mark::Waiting => '.' }).collect()
    }

    #[test]
    fn the_list_ticks_up_to_what_is_missing() {
        assert_eq!(marks(&rows(READY, None, true).unwrap()), "yyn....");
        assert_eq!(marks(&rows(READY, Some(Need::DeveloperMode), true).unwrap()), "yyyyyn.");
        let no_apple = Pc { apple: false, ..READY };
        assert_eq!(marks(&rows(no_apple, Some(Need::Phone), true).unwrap()), "ny.....");
        assert_eq!(marks(&rows(READY, Some(Need::Service), false).unwrap()), "ny.....");
    }

    #[test]
    fn a_missing_decoder_is_listed_even_for_a_known_phone() {
        let list = rows(Pc { decoder: Some("Install it."), ..READY }, None, false).unwrap();
        assert_eq!((list[1].mark, list[1].fix), (Mark::Missing, "Install it."));
        assert!(list[1].open.is_some());
    }

    #[test]
    fn a_known_phone_that_is_away_gets_no_list() {
        assert_eq!(rows(READY, None, false), None);
        assert_eq!(rows(READY, Some(Need::Phone), false), None);
        assert_eq!(rows(READY, Some(Need::Other), true), None, "its own message is not covered");
        assert!(rows(READY, Some(Need::Trust), false).is_some());
    }
}
