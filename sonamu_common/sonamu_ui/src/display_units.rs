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

    /// The smallest area holding both; an empty one (zero size) adds nothing
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let empty = |area: Self| area.size().width == 0 || area.size().height == 0;
        if empty(other) {
            return self;
        }
        if empty(self) {
            return other;
        }
        let [[l1, t1], [r1, b1]] = self.0;
        let [[l2, t2], [r2, b2]] = other.0;
        Self::new(l1.min(l2), t1.min(t2), r1.max(r2), b1.max(b2))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_to_px() {
        assert_eq!(1.9_f32.to_px(), 1);
        assert_eq!((-3.0_f32).to_px(), 0);
        assert_eq!(f32::NAN.to_px(), 0);
        assert_eq!(f32::INFINITY.to_px(), u32::MAX);
        assert_eq!(f64::NAN.to_px(), 0);
        assert_eq!(1e30_f64.to_px(), u32::MAX);
    }

    #[test]
    fn areas_never_have_a_negative_size() {
        let area = DisplayAreaPx::new(-10, 0, 20, 5);
        assert_eq!(area.size(), DisplayContainerSize::new(30, 5));
        // right/bot before left/top, the far corners, no overlap
        assert_eq!(
            DisplayAreaPx::new(5, 5, 0, 0).size(),
            DisplayContainerSize::new(0, 0)
        );
        assert_eq!(
            DisplayAreaPx::new(i32::MIN, 0, i32::MAX, 0).size().width,
            i32::MAX.cast_unsigned()
        );
        let apart = area.intersection(DisplayAreaPx::new(30, 1, 40, 4));
        assert_eq!(apart.size(), DisplayContainerSize::new(0, 3));
        assert_eq!(
            area.intersection(DisplayAreaPx::new(0, -5, 100, 2)),
            DisplayAreaPx::new(0, 0, 20, 2)
        );
    }

    #[test]
    fn fractional_edges_are_floored() {
        assert_eq!(
            DisplayAreaPx::from_f32(-0.5, 0.5, 9.5, f32::NAN),
            DisplayAreaPx::new(-1, 0, 9, 0)
        );
    }
}
