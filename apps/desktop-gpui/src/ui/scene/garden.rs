//! The garden of the Decisions screen (`spec-lote2.md` §3.2, §4.4): each
//! confirmed decision is a stone lantern. The floors of a lantern are its
//! version (up to three, and a `+` on the roof when it went further). The
//! lantern of the open decision glows amber and warms the ground around it;
//! the others keep a low ember. It lives at the foot of the index and goes
//! away when the list takes the room.

use super::{h2, mix, Cell, CellBuf, Owner, SceneLayer};
use crate::ui::tokens::night::{AMBER, DARK, GLOW, LAV, MUTED, PALE, ROCK, WEED};

/// Under these the garden is not drawn.
const MIN_COLS: usize = 29;
const MIN_ROWS: usize = 12;
/// Top fade of the spec.
const FADE_TOP: usize = 10;
/// From these rows on, the fireflies show.
const FIREFLY_ROWS: usize = 18;
/// The garden fades over two columns, so the first lantern can sit on the
/// second one (the spec puts it there) and still stay whole.
const GARDEN_FADE: usize = 2;
/// First column of a lantern, the step between them and their width.
const FIRST: i64 = 2;
const STEP: i64 = 5;
const WIDTH: i64 = 4;
/// The ground the open lantern warms, from `−2` to `+5` columns.
const WARM: std::ops::Range<i64> = -2..6;

/// A lantern of the garden: its version and whether it is the open decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lantern {
    /// Version of the decision; one floor per version, up to three.
    pub version: i64,
    /// Whether this is the decision open in the reader.
    pub open: bool,
}

/// The garden, with its lanterns newest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Garden {
    lanterns: Vec<Lantern>,
}

impl Garden {
    /// A garden for `lanterns` (newest first).
    pub fn new(lanterns: Vec<Lantern>) -> Self {
        Self { lanterns }
    }

    /// The lanterns that fit `cols`: the newest ones, always including the
    /// open one.
    fn shown(&self, cols: usize) -> Vec<Lantern> {
        let capacity = (cols as i64 - (FIRST + WIDTH)).max(0) as usize / STEP as usize + 1;
        let mut shown: Vec<Lantern> = self.lanterns.iter().take(capacity).copied().collect();
        if let Some(open) = self.lanterns.iter().find(|lantern| lantern.open) {
            if !shown.iter().any(|lantern| lantern.open) {
                if shown.len() == capacity {
                    shown.pop();
                }
                shown.push(*open);
            }
        }
        shown
    }

    /// Row of the ground under column `cx`.
    fn ground(rows: usize, cx: i64) -> i64 {
        rows as i64 - 5 - (2.5 * (cx as f64 / 9.0 + 0.6).sin()) as i64
    }

    fn ambient(cols: usize, rows: usize, buf: &mut CellBuf) {
        let ambient = Owner::Ambient;
        for cx in 0..cols as i64 {
            let ground = Self::ground(rows, cx);
            for cy in ground..rows as i64 {
                let rim = cy == ground;
                if !rim && h2(cx, cy, 31) <= 0.6 {
                    continue;
                }
                let ch = if rim && h2(cx, cy, 32) > 0.6 {
                    ','
                } else {
                    ' '
                };
                let tile = mix(ROCK, WEED, if rim { 0.35 } else { 0.1 });
                let alpha = if rim { 0.42 } else { 0.16 };
                buf.set(
                    cx,
                    cy,
                    Cell::tiled(ch, (WEED, 0.6), (tile, alpha), false, ambient),
                );
            }
        }
    }

    fn lantern(lantern: Lantern, slot: usize, rows: usize, t: f64, buf: &mut CellBuf) {
        let lx = FIRST + slot as i64 * STEP;
        let base = (0..WIDTH)
            .map(|k| Self::ground(rows, lx + k))
            .min()
            .unwrap_or(0)
            - 1;
        let i = slot as f64;
        let flick = 0.85 + 0.15 * (t * 2.3 + i * 1.9).sin() * (t * 3.7 + i).sin();
        let owner = Owner::Object(10 + slot as u16);
        // Base and pillar.
        for k in 0..WIDTH {
            let ch = if k == 1 || k == 2 { '=' } else { ' ' };
            buf.set(
                lx + k,
                base,
                Cell::tiled(ch, (MUTED, 0.5), (ROCK, 0.55), false, owner),
            );
        }
        buf.set(
            lx + 1,
            base - 1,
            Cell::tiled(' ', (MUTED, 0.0), (ROCK, 0.48), false, owner),
        );
        buf.set(
            lx + 2,
            base - 1,
            Cell::tiled(' ', (MUTED, 0.0), (ROCK, 0.40), false, owner),
        );
        // One floor per version, up to three.
        let floors = lantern.version.clamp(1, 3);
        let mut y = base - 2;
        for floor in 0..floors {
            buf.set(
                lx,
                y,
                Cell::tiled(' ', (MUTED, 0.0), (ROCK, 0.50), false, owner),
            );
            buf.set(
                lx + 3,
                y,
                Cell::tiled(' ', (MUTED, 0.0), (ROCK, 0.42), false, owner),
            );
            for k in 1..=2 {
                let cell = if lantern.open {
                    Cell::tiled(
                        if floor == 0 { 'o' } else { ':' },
                        (DARK, 0.6),
                        (GLOW, 0.90 * flick),
                        true,
                        owner,
                    )
                } else {
                    Cell::tiled(
                        if floor == 0 { ':' } else { '.' },
                        (AMBER, 0.55),
                        (AMBER, 0.22 * flick),
                        false,
                        owner,
                    )
                };
                buf.set(lx + k, y, cell);
            }
            y -= 1;
        }
        // Roof and finial; a version past three marks the roof with a `+`.
        for k in 0..WIDTH {
            let ch = match k {
                0 => '/',
                3 => '\\',
                1 if lantern.version > 3 => '+',
                _ => '^',
            };
            buf.set(
                lx + k,
                y,
                Cell::tiled(ch, (PALE, 0.30), (mix(ROCK, LAV, 0.25), 0.52), false, owner),
            );
        }
        for k in 1..=2 {
            let alpha = if k == 1 { 0.45 } else { 0.38 };
            buf.set(
                lx + k,
                y - 1,
                Cell::tiled(
                    ' ',
                    (MUTED, 0.0),
                    (mix(ROCK, LAV, 0.25), alpha),
                    false,
                    owner,
                ),
            );
        }
        // The open lantern warms the ground around it.
        if lantern.open {
            for dx in WARM {
                let cx = lx + dx;
                let ground = Self::ground(rows, cx);
                if let Some(cell) = buf.ambient_mut(cx, ground) {
                    if let Some((rgb, alpha)) = cell.tile {
                        cell.tile = Some((mix(rgb, AMBER, 0.35), (alpha + 0.05).min(1.0)));
                    }
                }
            }
        }
    }

    fn fireflies(rows: usize, t: f64, buf: &mut CellBuf) {
        if rows < FIREFLY_ROWS {
            return;
        }
        let cols = buf.cols();
        for i in 0..5 {
            let i = i as f64;
            let x = (i * 7.0 + 3.0 + 2.0 * (t * 0.4 + i).sin()).rem_euclid(cols as f64);
            let y = (rows as f64 - 14.0 - 5.0 * h2(i as i64, 1, 33)
                + 1.5 * (t * 0.7 + i * 2.0).sin()) as i64;
            let alpha = (t * 0.9 + i * 1.3).sin().max(0.0);
            buf.set_if_blank(
                x as i64,
                y,
                Cell::glyph('·', AMBER, 0.75 * alpha, Owner::Ambient),
            );
        }
    }
}

impl SceneLayer for Garden {
    fn min_size(&self) -> (usize, usize) {
        (MIN_COLS, MIN_ROWS)
    }

    fn fade_top(&self) -> usize {
        FADE_TOP
    }

    fn side_fade(&self) -> usize {
        GARDEN_FADE
    }

    fn cells(&self, t: f64, buf: &mut CellBuf) {
        let (cols, rows) = (buf.cols(), buf.rows());
        Self::ambient(cols, rows, buf);
        for (slot, lantern) in self.shown(cols).into_iter().enumerate() {
            Self::lantern(lantern, slot, rows, t, buf);
        }
        Self::fireflies(rows, t, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::scene::frame;
    use crate::ui::scene::tests::assert_never_clipped;

    fn garden() -> Garden {
        Garden::new(vec![
            Lantern {
                version: 2,
                open: true,
            },
            Lantern {
                version: 2,
                open: false,
            },
            Lantern {
                version: 2,
                open: false,
            },
            Lantern {
                version: 2,
                open: false,
            },
            Lantern {
                version: 3,
                open: false,
            },
        ])
    }

    #[test]
    fn scene_objects_are_never_clipped() {
        assert_never_clipped(&garden(), (29, 80), (12, 44));
    }

    #[test]
    fn the_garden_goes_under_its_minimum() {
        assert!(frame(&garden(), 2.4, 28, 35).is_none());
        assert!(frame(&garden(), 2.4, 29, 11).is_none());
        assert!(frame(&garden(), 2.4, 29, 12).is_some());
    }

    #[test]
    fn every_lantern_of_the_index_fits_on_its_lane() {
        // 29 columns: five lanes, ending at column `cols − 4`.
        let garden = garden();
        assert_eq!(garden.shown(29).len(), 5);
        assert_eq!(FIRST + 4 * STEP + WIDTH - 1, 29 - 4);
        // 24 columns: four lanes, the newest first.
        assert_eq!(garden.shown(24).len(), 4);
    }

    #[test]
    fn the_open_lantern_always_shows() {
        // The open decision is the oldest, past the lanes of a narrow garden.
        let mut lanterns = vec![
            Lantern {
                version: 2,
                open: false,
            };
            6
        ];
        lanterns[5].open = true;
        let garden = Garden::new(lanterns);
        let shown = garden.shown(24);
        assert_eq!(shown.len(), 4);
        assert!(shown.iter().any(|lantern| lantern.open));
    }

    #[test]
    fn the_lantern_drawn_for_the_open_decision_is_the_lit_one() {
        let mut lanterns = vec![
            Lantern {
                version: 2,
                open: false,
            };
            6
        ];
        lanterns[5] = Lantern {
            version: 3,
            open: true,
        };
        let done = frame(&Garden::new(lanterns), 2.4, 29, 30).expect("drawn");
        let glow = done
            .cells
            .iter()
            .filter(|cell| cell.tile.is_some_and(|(rgb, _)| rgb == GLOW))
            .count();
        assert!(glow > 0, "the open decision must be the lit lantern");
    }

    #[test]
    fn the_fireflies_need_room_under_the_top_fade() {
        let fireflies = |rows| {
            frame(&garden(), 2.4, 29, rows)
                .map(|done| done.cells.iter().filter(|cell| cell.ch == '·').count())
                .unwrap_or_default()
        };
        assert_eq!(fireflies(17), 0);
        assert!(fireflies(30) > 0);
    }
}
