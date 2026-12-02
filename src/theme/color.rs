use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Straight-alpha RGBA colour, written in JSON as `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Same colour with its alpha multiplied by `f`.
    pub fn with_alpha(self, f: f32) -> Self {
        Self { a: (self.a as f32 * f).round().clamp(0.0, 255.0) as u8, ..self }
    }

    /// Mixes toward white by `f` (0..1).
    pub fn lighten(self, f: f32) -> Self {
        let m = |c: u8| (c as f32 + (255.0 - c as f32) * f).round() as u8;
        Self { r: m(self.r), g: m(self.g), b: m(self.b), a: self.a }
    }

    /// Mixes toward black by `f` (0..1).
    pub fn darken(self, f: f32) -> Self {
        let m = |c: u8| (c as f32 * (1.0 - f)).round() as u8;
        Self { r: m(self.r), g: m(self.g), b: m(self.b), a: self.a }
    }

    pub fn opaque(self) -> Self {
        Self { a: 255, ..self }
    }

    pub fn hex(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }
}

impl FromStr for Color {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let h = s.trim().strip_prefix('#').ok_or_else(|| format!("`{s}`: colour must start with #"))?;
        let bad = || format!("`{s}`: expected #rgb, #rgba, #rrggbb or #rrggbbaa");
        let nib = |c: char| c.to_digit(16).map(|v| v as u8).ok_or_else(bad);
        let chars: Vec<char> = h.chars().collect();
        let v: Vec<u8> = match chars.len() {
            3 | 4 => chars.iter().map(|&c| nib(c).map(|v| v * 17)).collect::<Result<_, _>>()?,
            6 | 8 => chars
                .chunks(2)
                .map(|p| Ok(nib(p[0])? * 16 + nib(p[1])?))
                .collect::<Result<_, String>>()?,
            _ => return Err(bad()),
        };
        Ok(Color { r: v[0], g: v[1], b: v[2], a: v.get(3).copied().unwrap_or(255) })
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_forms() {
        assert_eq!("#fff".parse::<Color>().unwrap(), Color::rgb(255, 255, 255));
        assert_eq!("#0008".parse::<Color>().unwrap(), Color::rgba(0, 0, 0, 0x88));
        assert_eq!("#89b4fa".parse::<Color>().unwrap(), Color::rgb(0x89, 0xb4, 0xfa));
        assert_eq!("#11223344".parse::<Color>().unwrap(), Color::rgba(0x11, 0x22, 0x33, 0x44));
        assert!("89b4fa".parse::<Color>().is_err());
        assert!("#12345".parse::<Color>().is_err());
    }
}
