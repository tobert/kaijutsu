//! The music glyphs the engraver draws, by SMuFL name.
//!
//! `glyphs!` builds the constants and `ALL` from one list, and the font cache
//! loads `ALL`. A glyph the layout can name is therefore one the SVG writer
//! can draw.

macro_rules! glyphs {
    ($($name:ident = $codepoint:literal,)*) => {
        $(pub const $name: u32 = $codepoint;)*
        /// Every glyph the engraver draws.
        pub const ALL: &[u32] = &[$($codepoint),*];
    };
}

glyphs! {
    SEGNO = 0xE047,
    CODA = 0xE048,
    G_CLEF = 0xE050,
    C_CLEF = 0xE05C,
    F_CLEF = 0xE062,
    PERCUSSION_CLEF = 0xE069,
    TIME_0 = 0xE080,
    TIME_1 = 0xE081,
    TIME_2 = 0xE082,
    TIME_3 = 0xE083,
    TIME_4 = 0xE084,
    TIME_5 = 0xE085,
    TIME_6 = 0xE086,
    TIME_7 = 0xE087,
    TIME_8 = 0xE088,
    TIME_9 = 0xE089,
    TIME_COMMON = 0xE08A,
    TIME_CUT = 0xE08B,
    HEAD_BREVE = 0xE0A0,
    HEAD_WHOLE = 0xE0A2,
    HEAD_HALF = 0xE0A3,
    HEAD_FILLED = 0xE0A4,
    CROSS_WHOLE = 0xE0A7,
    CROSS_HALF = 0xE0A8,
    CROSS_FILLED = 0xE0A9,
    AUGMENTATION_DOT = 0xE1E7,
    FLAG_8_UP = 0xE240,
    FLAG_8_DOWN = 0xE241,
    FLAG_16_UP = 0xE242,
    FLAG_16_DOWN = 0xE243,
    FLAG_32_UP = 0xE244,
    FLAG_32_DOWN = 0xE245,
    FLAG_64_UP = 0xE246,
    FLAG_64_DOWN = 0xE247,
    FLAT = 0xE260,
    NATURAL = 0xE261,
    SHARP = 0xE262,
    DOUBLE_SHARP = 0xE263,
    DOUBLE_FLAT = 0xE264,
    ACCENT = 0xE4A0,
    STACCATO = 0xE4A2,
    TENUTO = 0xE4A4,
    MARCATO = 0xE4AC,
    FERMATA = 0xE4C0,
    BREATH = 0xE4CE,
    REST_BREVE = 0xE4E2,
    REST_WHOLE = 0xE4E3,
    REST_HALF = 0xE4E4,
    REST_QUARTER = 0xE4E5,
    REST_8 = 0xE4E6,
    REST_16 = 0xE4E7,
    REST_32 = 0xE4E8,
    REST_64 = 0xE4E9,
    DYNAMIC_P = 0xE520,
    DYNAMIC_F = 0xE522,
    DYNAMIC_PPP = 0xE52A,
    DYNAMIC_PP = 0xE52B,
    DYNAMIC_MP = 0xE52C,
    DYNAMIC_MF = 0xE52D,
    DYNAMIC_FF = 0xE52F,
    DYNAMIC_FFF = 0xE530,
    TRILL = 0xE566,
    TURN = 0xE567,
    SHORT_TRILL = 0xE56C,
    MORDENT = 0xE56D,
    DOWN_BOW = 0xE610,
    UP_BOW = 0xE612,
}
