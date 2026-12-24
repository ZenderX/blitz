//! The bytes of images one paint makes or takes from the document's cache. A scene holds
//! every one of them until it is rendered, so past a total they are made smaller. What a
//! paint holds then always fits the cache, and a page which does not change makes nothing
//! after its first frame.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use blitz_dom::node::SliceKey;

/// Bytes of made images one paint holds
const CAP: usize = 64 << 20;
/// The part of them which background patterns take: these are made on the CPU, so this
/// also bounds what a paint of changed patterns costs
const PATTERN_CAP: usize = 8 << 20;

/// What kind of image is asked for, which decides the cap on it
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Slice,
    Pattern,
}

/// One paint's images, shared with the painters of its sub-documents
#[derive(Default)]
pub(crate) struct MadeImages {
    /// The size given for each image asked for, so that asking again costs nothing
    granted: RefCell<HashMap<SliceKey, [u32; 2]>>,
    /// Bytes taken so far, in all and by patterns
    taken: Rc<Cell<(usize, usize)>>,
}

impl MadeImages {
    /// Those of a sub-document, under the same total
    pub(crate) fn for_sub_document(&self) -> Self {
        Self {
            granted: RefCell::default(),
            taken: Rc::clone(&self.taken),
        }
    }

    /// The size to make the image at which `key` asks for, with `key.size` its size when
    /// there is room. The first half of a cap goes as asked; each image after it takes
    /// at most a sixteenth of what is left.
    pub(crate) fn grant(&self, key: SliceKey, kind: Kind) -> [u32; 2] {
        if let Some(&size) = self.granted.borrow().get(&key) {
            return size;
        }
        let (all, patterns) = self.taken.get();
        let room = |taken: usize, cap: usize, bytes: usize| {
            if taken + bytes <= cap / 2 {
                bytes
            } else {
                bytes.min(cap.saturating_sub(taken) / 16)
            }
        };
        let [width, height] = key.size;
        let wanted = width as usize * height as usize * 4;
        let mut allowed = room(all, CAP, wanted);
        if matches!(kind, Kind::Pattern) {
            allowed = allowed.min(room(patterns, PATTERN_CAP, wanted));
        }
        let size = if allowed >= wanted {
            key.size
        } else {
            let pixels = (allowed / 4).max(1) as u32;
            let shrink = (f64::from(pixels) / (f64::from(width) * f64::from(height))).sqrt();
            let width = ((f64::from(width) * shrink) as u32).clamp(1, pixels);
            let height = ((f64::from(height) * shrink) as u32).clamp(1, pixels / width);
            [width, height]
        };
        let bytes = size[0] as usize * size[1] as usize * 4;
        let patterns = match kind {
            Kind::Pattern => patterns + bytes,
            Kind::Slice => patterns,
        };
        self.taken.set((all + bytes, patterns));
        self.granted.borrow_mut().insert(key, size);
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_dom::node::SliceSource;

    fn ask(source: u64, side: u32) -> SliceKey {
        SliceKey {
            source: SliceSource::Image(source),
            part: [0; 6],
            size: [side, side],
        }
    }

    fn bytes([width, height]: [u32; 2]) -> usize {
        width as usize * height as usize * 4
    }

    // However many images a page asks for, a scene holds a bounded number of bytes
    #[test]
    fn a_paint_stays_under_its_caps_and_asks_again_for_nothing() {
        let paint = MadeImages::default();
        let child = paint.for_sub_document();
        let slices: usize = (0..1000)
            .map(|n| bytes(paint.grant(ask(n, 2048), Kind::Slice)))
            .sum();
        // Past a spent cap each image keeps one pixel
        assert!(slices <= CAP + 4000, "{slices}");
        let patterns: usize = (1000..2000)
            .map(|n| bytes(child.grant(ask(n, 512), Kind::Pattern)))
            .sum();
        assert!(slices + patterns <= CAP + 8000, "{slices} {patterns}");
        let taken = paint.taken.get();
        assert_eq!(paint.grant(ask(0, 2048), Kind::Slice), [2048, 2048]);
        assert_eq!(paint.taken.get(), taken);
    }

    #[test]
    fn patterns_take_no_more_than_their_share() {
        let paint = MadeImages::default();
        let patterns: usize = (0..1000)
            .map(|n| bytes(paint.grant(ask(n, 512), Kind::Pattern)))
            .sum();
        assert!(patterns <= PATTERN_CAP + 4000, "{patterns}");
        assert_eq!(paint.grant(ask(5000, 2048), Kind::Slice), [2048, 2048]);
    }

    #[test]
    fn a_thin_image_past_the_cap_stays_within_its_room() {
        let paint = MadeImages::default();
        for n in 0..1000 {
            paint.grant(ask(n, 2048), Kind::Slice);
        }
        let thin = SliceKey {
            size: [1, 4096],
            ..ask(5000, 1)
        };
        assert!(bytes(paint.grant(thin, Kind::Slice)) <= 4096);
    }
}
