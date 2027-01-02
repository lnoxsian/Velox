#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum ParserState {
    Ground,
    Escape,
    CSI,
    CsiIgnore,
    OSC,
    OscEscape,
    OscIgnore,
    OscIgnoreEscape,
    DCS,
    DcsEscape,
    DcsIgnore,
    DcsIgnoreEscape,
    /// APC string (`ESC _`), used by the Kitty graphics protocol.
    Apc,
    ApcEscape,
    EscapeDesignateG0,
    EscapeDesignateG1,
    EscapeDesignateG2,
    EscapeDesignateG3,
}
