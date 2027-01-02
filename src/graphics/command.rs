//! Parsing of the `G<key>=<value>,...;<payload>` control data.

use super::GraphicsError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Transmit,
    TransmitAndDisplay,
    Query,
    Display,
    Delete,
    /// `a=f`: transmits the data of an animation frame.
    Frame,
    /// `a=a`: controls an animation.
    Control,
    /// `a=c`: draws part of one frame onto another.
    Compose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PixelFormat {
    Rgb,
    #[default]
    Rgba,
    Png,
}

/// Parsed control data. Keys are named after their use in transmitting and displaying images;
/// the animation actions give several of them another meaning. Numeric keys default to 0, which the protocol defines as "unspecified".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GraphicsCommand {
    /// `a`; `None` when the key is absent, as in continuation chunks.
    pub action: Option<Action>,
    /// `f`; `None` when absent.
    pub format: Option<PixelFormat>,
    /// `q`; `None` when absent.
    pub quiet: Option<u32>,
    /// `t` named something other than direct (in-band) transmission.
    pub indirect_medium: bool,
    /// `o=z`
    pub zlib: bool,
    /// `m=1`
    pub more: bool,
    /// `i`
    pub image_id: u32,
    /// `I`
    pub image_number: u32,
    /// `p`
    pub placement_id: u32,
    /// `s`, `v`
    pub data_width: u32,
    pub data_height: u32,
    /// `x`, `y`, `w`, `h`
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    /// `X`, `Y`
    pub cell_x_offset: u32,
    pub cell_y_offset: u32,
    /// `c`, `r`
    pub columns: u32,
    pub rows: u32,
    /// `z`
    pub z_index: i32,
    /// `C=1`
    pub keep_cursor: bool,
    /// `U=1`
    pub unicode_placeholder: bool,
    /// `P` or `Q`
    pub relative: bool,
    /// `d`; `None` when absent.
    pub delete: Option<u8>,
}

impl GraphicsCommand {
    /// Parses control data. On failure the partially parsed command is returned alongside the
    /// error so the reply can still name the image it refers to.
    pub fn parse(control: &[u8]) -> Result<Self, (Self, GraphicsError)> {
        let mut cmd = Self::default();
        let mut error = None;
        for pair in control.split(|&b| b == b',') {
            if pair.is_empty() {
                continue;
            }
            let result = match pair {
                [key, b'=', value @ ..] if !value.is_empty() => cmd.set(*key, value),
                _ => Err(GraphicsError::invalid("malformed control data")),
            };
            if let Err(e) = result {
                error.get_or_insert(e);
            }
        }
        match error {
            Some(e) => Err((cmd, e)),
            None => Ok(cmd),
        }
    }

    pub fn quiet_level(&self) -> u32 {
        self.quiet.unwrap_or(0)
    }

    /// True for a chunk that continues `first`: it describes no new image and has no action, save
    /// for `a=f` which is repeated on every chunk of a frame.
    pub fn continues(&self, first: &Self) -> bool {
        (self.action.is_none()
            || self.action == Some(Action::Frame) && self.action == first.action)
            && self.format.is_none()
            && self.data_width == 0
            && self.data_height == 0
            && (self.image_id == 0 || self.image_id == first.image_id)
    }

    fn set(&mut self, key: u8, value: &[u8]) -> Result<(), GraphicsError> {
        match key {
            b'a' => {
                self.action = Some(match value {
                    b"t" => Action::Transmit,
                    b"T" => Action::TransmitAndDisplay,
                    b"q" => Action::Query,
                    b"p" => Action::Display,
                    b"d" => Action::Delete,
                    b"f" => Action::Frame,
                    b"a" => Action::Control,
                    b"c" => Action::Compose,
                    _ => return Err(GraphicsError::invalid("unknown action")),
                });
            }
            b'f' => {
                self.format = Some(match value {
                    b"24" => PixelFormat::Rgb,
                    b"32" => PixelFormat::Rgba,
                    b"100" => PixelFormat::Png,
                    _ => return Err(GraphicsError::invalid("unknown pixel format")),
                });
            }
            b't' => self.indirect_medium = value != b"d",
            b'o' => match value {
                b"z" => self.zlib = true,
                _ => return Err(GraphicsError::invalid("unknown compression")),
            },
            b'd' => match value {
                [selector] => self.delete = Some(*selector),
                _ => return Err(GraphicsError::invalid("unknown delete selector")),
            },
            b'z' => self.z_index = parse_number(value)?,
            b'q' => self.quiet = Some(parse_number(value)?),
            b'm' => self.more = parse_number::<u32>(value)? != 0,
            b'C' => self.keep_cursor = parse_number::<u32>(value)? == 1,
            b'U' => self.unicode_placeholder = parse_number::<u32>(value)? != 0,
            b'P' | b'Q' => self.relative |= parse_number::<u32>(value)? != 0,
            b'i' => self.image_id = parse_number(value)?,
            b'I' => self.image_number = parse_number(value)?,
            b'p' => self.placement_id = parse_number(value)?,
            b's' => self.data_width = parse_number(value)?,
            b'v' => self.data_height = parse_number(value)?,
            b'x' => self.src_x = parse_number(value)?,
            b'y' => self.src_y = parse_number(value)?,
            b'w' => self.src_w = parse_number(value)?,
            b'h' => self.src_h = parse_number(value)?,
            b'X' => self.cell_x_offset = parse_number(value)?,
            b'Y' => self.cell_y_offset = parse_number(value)?,
            b'c' => self.columns = parse_number(value)?,
            b'r' => self.rows = parse_number(value)?,
            // Unknown keys are ignored for forward compatibility.
            _ => {}
        }
        Ok(())
    }
}

/// Answers a feature query (`a=q` with `e=<action>`): `e` and those of the given keys that are
/// supported for that action, as `key=value` pairs. `None` if it is not a feature query, and an
/// empty string if the action is not supported.
pub fn supported_features(control: &[u8]) -> Option<String> {
    let pairs = || {
        control.split(|&b| b == b',').filter_map(|pair| match pair {
            [key, b'=', value @ ..] => Some((*key, value)),
            _ => None,
        })
    };
    if !pairs().any(|pair| pair == (b'a', b"q")) {
        return None;
    }
    let (_, action) = pairs().find(|(key, _)| *key == b'e')?;
    const TRANSMIT: &str = "ftosv";
    const DISPLAY: &str = "xywhXYcrCzp";
    let keys = match action {
        b"t" | b"q" => [TRANSMIT, ""],
        b"T" => [TRANSMIT, DISPLAY],
        b"p" => ["", DISPLAY],
        b"f" => [TRANSMIT, "xycrzXY"],
        b"a" => ["", "srzcv"],
        b"c" => ["", "crxywhXYC"],
        b"d" => ["", "dxyzp"],
        _ => return Some(String::new()),
    };
    let mut reply = format!("e={}", char::from(action[0]));
    for (key, value) in pairs() {
        let known = match (key, value) {
            (b't', _) | (b'f', b"32") => false,
            (b'X', _) if action == b"f" => value == b"1",
            (b'C', _) => value == b"1",
            (b's', _) if action == b"a" => matches!(value, b"1" | b"2" | b"3"),
            (b'd', [selector]) => b"acfnipqrxyz".contains(&selector.to_ascii_lowercase()),
            (b'f' | b'o', _) => GraphicsCommand::default().set(key, value).is_ok(),
            (b'z', _) => parse_number::<i32>(value).is_ok_and(|n| n != 0),
            _ => parse_number::<u32>(value).is_ok_and(|n| n != 0),
        };
        // Everything that gets here is a short number or a single letter.
        if known && value.len() <= 11 && keys.iter().any(|k| k.contains(char::from(key))) {
            reply.push_str(&format!(",{}={}", char::from(key), String::from_utf8_lossy(value)));
        }
    }
    Some(reply)
}

fn parse_number<T: std::str::FromStr>(value: &[u8]) -> Result<T, GraphicsError> {
    std::str::from_utf8(value)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(GraphicsError::invalid("invalid number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_keys_and_ignores_unknown() {
        let cmd =
            GraphicsCommand::parse(b"a=T,f=100,i=7,p=3,z=-5,c=10,r=4,C=1,m=1,q=2,k=9").unwrap();
        assert_eq!(cmd.action, Some(Action::TransmitAndDisplay));
        assert_eq!(cmd.format, Some(PixelFormat::Png));
        assert_eq!((cmd.image_id, cmd.placement_id, cmd.z_index), (7, 3, -5));
        assert_eq!((cmd.columns, cmd.rows), (10, 4));
        assert!(cmd.keep_cursor && cmd.more);
        assert_eq!(cmd.quiet_level(), 2);
        assert_eq!(GraphicsCommand::parse(b"").unwrap(), GraphicsCommand::default());
    }

    #[test]
    fn frame_chunks_repeat_the_action() {
        let parse = |s: &[u8]| GraphicsCommand::parse(s).unwrap();
        let (frame, image) = (parse(b"a=f,i=3,f=100,m=1"), parse(b"a=t,i=3,f=100,m=1"));
        for chunk in [&b"a=f,m=1"[..], b"a=f,i=3,m=0", b"m=0"] {
            assert!(parse(chunk).continues(&frame));
        }
        assert!(!parse(b"a=f,i=4,m=0").continues(&frame));
        assert!(!parse(b"a=f,i=3,f=100").continues(&frame));
        assert!(!parse(b"a=f,m=0").continues(&image));
    }

    #[test]
    fn feature_queries_list_supported_keys_only() {
        let query = |s: &[u8]| supported_features(s);
        assert_eq!(query(b"a=q,i=31,s=1,v=1"), None);
        assert_eq!(query(b"a=t,i=31,e=f"), None);
        assert_eq!(query(b"a=q,i=31,e=T,U=1,C=1").as_deref(), Some("e=T,C=1"));
        assert_eq!(query(b"a=q,i=31,e=f,r=1,X=1").as_deref(), Some("e=f,r=1,X=1"));
        assert_eq!(query(b"a=q,i=31,e=f,t=f,f=100,X=2,z=-4").as_deref(), Some("e=f,f=100,z=-4"));
        assert_eq!(query(b"a=q,i=31,e=r").as_deref(), Some(""));
        assert_eq!(query(b"a=q,e=d,d=\x07,x=\x1b[c,p=3").as_deref(), Some("e=d,p=3"));
        assert_eq!(query(b"a=q,e=").as_deref(), Some(""));
    }

    #[test]
    fn errors_keep_the_image_id() {
        for bad in [
            &b"s=99999999999,i=7"[..],
            b"i=7,a=x",
            b"f=1,i=7",
            b"junk,i=7",
            b"i=7,s=",
            b"i=7,s=-1",
            b"i=7,d=ab",
        ] {
            let (cmd, _) = GraphicsCommand::parse(bad).unwrap_err();
            assert_eq!(cmd.image_id, 7);
        }
    }
}
