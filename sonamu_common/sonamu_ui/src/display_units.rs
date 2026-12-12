/// Used for the container's size when asking child for UI.
/// In exclusively pixels.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct DisplayContainerSize {
    pub width: u32,
    pub height: u32,
}
impl DisplayContainerSize {
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// In exclusively pixels; signed, so something placed partly off the top/left keeps its size.
/// `[[left, top], [right, bot]]`
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct DisplayAreaPx(pub [[i32; 2]; 2]);
impl DisplayAreaPx {
    /// From edges in fractional px, each floored (so a shift doesn't change the size)
    #[must_use]
    pub fn from_f32(left: f32, top: f32, right: f32, bot: f32) -> Self {
        let px = |x: f32| x.floor() as i32;
        Self::new(px(left), px(top), px(right), px(bot))
    }

    #[must_use]
    pub const fn new(left: i32, top: i32, right: i32, bot: i32) -> Self {
        Self([[left, top], [right, bot]])
    }

    /// The part in both; zero-sized if they don't overlap
    #[must_use]
    pub fn intersection(self, other: Self) -> Self {
        let [[l1, t1], [r1, b1]] = self.0;
        let [[l2, t2], [r2, b2]] = other.0;
        let (left, top) = (l1.max(l2), t1.max(t2));
        Self::new(left, top, r1.min(r2).max(left), b1.min(b2).max(top))
    }

    /// Zero if right/bot is before left/top
    pub fn size(&self) -> DisplayContainerSize {
        let [[left, top], [right, bot]] = self.0;
        DisplayContainerSize {
            width: right.saturating_sub(left).max(0).cast_unsigned(),
            height: bot.saturating_sub(top).max(0).cast_unsigned(),
        }
    }
}

/// A float to whole px, like `as u32`: the fraction is cut, negatives and NaN become 0, too large saturates
pub trait ToPx {
    fn to_px(self) -> u32;
}
impl ToPx for f32 {
    #[expect(clippy::cast_sign_loss, reason = "clamped to 0")]
    fn to_px(self) -> u32 {
        self.max(0.0) as u32
    }
}
impl ToPx for f64 {
    #[expect(clippy::cast_sign_loss, reason = "clamped to 0")]
    fn to_px(self) -> u32 {
        self.max(0.0) as u32
    }
}
