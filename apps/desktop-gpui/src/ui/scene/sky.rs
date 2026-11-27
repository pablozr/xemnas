//! The sky of the Visão (`spec-lote2.md` §3.2, `telas-v5.md` §4.1): each
//! part of the project is a constellation (a bright star per decision, a dim
//! `o` where it has none), each interaction a dashed arc a comet runs along,
//! each decision the overview does not include yet an amber star. The mascot
//! watches from the hill.

use super::{h2, mix, noise, Cell, CellBuf, Owner, SceneLabel, SceneLayer, MASCOT_ROWS, SIDE_FADE};
use crate::ui::tokens::night::{AMBER, DARK, GLOW, LAV, MUTED, PALE, ROCK};

/// Under these the sky is not drawn.
const MIN_COLS: usize = 48;
const MIN_ROWS: usize = 12;
/// Top fade of the spec.
const FADE_TOP: usize = 6;
/// From these rows on, the hill with the mascot shows.
const HILL_ROWS: usize = 24;
/// From these columns on, the Milky Way shows.
const MILKY_COLS: usize = 72;
/// The reference the constellations are laid on: 120 columns, and their
/// stars and labels between rows 0 and 19 of the sky.
const REF_COLS: f64 = 120.0;
const REF_SKY_ROWS: f64 = 19.0;
/// Columns from the right edge to the hill's peak.
const PEAK_FROM_RIGHT: usize = 19;
/// Rows the hill keeps under the sky (its rim at the peak, and a row more).
const HILL_HEIGHT: i64 = 12;
/// Comets: seconds to run an arc, and the length of the tail.
const COMET_SECONDS: f64 = 6.0;
const TAIL: usize = 6;

/// A column and a row of the reference.
type At = (i64, i64);

/// The stars of each constellation and where its label goes, on the
/// reference.
const CONSTELLATIONS: [(&[At], At); 3] = [
    (&[(8, 13), (17, 6), (24, 11)], (6, 16)),
    (&[(44, 5), (52, 11), (60, 4), (55, 1)], (43, 14)),
    (&[(76, 12), (84, 5), (93, 9), (88, 15)], (70, 18)),
];
/// Where the new decisions shine, on the reference.
const NEW_STARS: [(i64, i64); 5] = [(32, 2), (36, 17), (68, 2), (104, 3), (66, 19)];

/// A part of the project: its name and the decisions in force on it.
#[derive(Clone, Debug, PartialEq)]
pub struct SkyPart {
    /// Name of the part.
    pub name: String,
    /// Decisions in force tied to it.
    pub decisions: usize,
    /// The label in full (`part · N decisions`).
    pub label: String,
}

/// The sky, with the first three parts, the interactions between them (as
/// positions in `parts`) and the decisions the overview does not include.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sky {
    parts: Vec<SkyPart>,
    flows: Vec<(usize, usize)>,
    new: usize,
}

/// How the reference maps onto a grid.
struct Layout {
    cols: usize,
    top: i64,
    bottom: i64,
}

impl Layout {
    fn of(cols: usize, rows: usize) -> Self {
        let top = FADE_TOP.min(rows / 3) as i64;
        let bottom = if Sky::has_hill(rows) {
            rows as i64 - HILL_HEIGHT
        } else {
            rows as i64 - 1
        };
        Self { cols, top, bottom }
    }

    fn at(&self, (x, y): (i64, i64)) -> (i64, i64) {
        let side = SIDE_FADE as f64;
        let width = self.cols as f64 - 2.0 * side - 1.0;
        let height = (self.bottom - self.top) as f64;
        (
            (side + x as f64 / REF_COLS * width).round() as i64,
            self.top + (y as f64 / REF_SKY_ROWS * height).round() as i64,
        )
    }
}

impl Sky {
    /// A sky for `parts` (the first three are drawn), `flows` between them
    /// and `new` decisions out of the overview.
    pub fn new(parts: Vec<SkyPart>, flows: Vec<(usize, usize)>, new: usize) -> Self {
        let parts: Vec<SkyPart> = parts.into_iter().take(CONSTELLATIONS.len()).collect();
        let flows = flows
            .into_iter()
            .filter(|&(a, b)| a != b && a < parts.len() && b < parts.len())
            .take(CONSTELLATIONS.len())
            .collect();
        Self {
            parts,
            flows,
            new: new.min(NEW_STARS.len()),
        }
    }

    /// Whether the hill with the mascot shows.
    pub fn has_hill(rows: usize) -> bool {
        rows >= HILL_ROWS
    }

    /// Whether the Milky Way shows.
    pub fn has_milky_way(cols: usize) -> bool {
        cols >= MILKY_COLS
    }

    /// The hill's rim at column `cx`.
    fn ridge(cols: usize, rows: usize, cx: i64) -> i64 {
        let peak = (cols - PEAK_FROM_RIGHT) as f64;
        let base = rows as f64 - 1.0;
        let bump = 6.0 * (-((cx as f64 - peak) / 10.0).powi(2)).exp();
        (base - 2.0 - 2.0 * noise(cx as f64 / 9.0, 0.5, 21) - bump) as i64
    }

    fn ambient(cols: usize, rows: usize, t: f64, buf: &mut CellBuf) {
        let ambient = Owner::Ambient;
        let milky = Self::has_milky_way(cols);
        let hill = Self::has_hill(rows);
        for cx in 0..cols as i64 {
            let ground = if hill {
                Self::ridge(cols, rows, cx)
            } else {
                rows as i64
            };
            for cy in 0..ground {
                let dist = ((cy - 2) as f64 - (cx - 10) as f64 * 0.12).abs();
                if milky && dist < 5.0 && h2(cx, cy, 3) > 0.80 + dist * 0.03 {
                    buf.set(cx, cy, Cell::glyph('.', MUTED, 0.22, ambient));
                } else if h2(cx, cy, 5) > 0.985 {
                    let twinkle =
                        0.5 + 0.5 * (t * 0.8 + h2(cx, cy, 6) * std::f64::consts::TAU).sin();
                    let ch = if h2(cx, cy, 7) > 0.7 { '+' } else { '.' };
                    buf.set(
                        cx,
                        cy,
                        Cell::glyph(ch, MUTED, 0.25 + 0.3 * twinkle, ambient),
                    );
                }
            }
            for cy in ground.max(0)..rows as i64 {
                let cell = if cy == ground {
                    Cell::tiled(
                        ' ',
                        (MUTED, 0.0),
                        (mix(ROCK, LAV, 0.15), 0.40),
                        false,
                        ambient,
                    )
                } else {
                    Cell::tiled(' ', (MUTED, 0.0), (ROCK, 0.14), false, ambient)
                };
                buf.set(cx, cy, cell);
            }
        }
    }

    fn stars(&self, layout: &Layout, part: usize) -> Vec<(i64, i64)> {
        CONSTELLATIONS[part]
            .0
            .iter()
            .map(|&star| layout.at(star))
            .collect()
    }

    fn constellations(&self, layout: &Layout, buf: &mut CellBuf) {
        for (index, part) in self.parts.iter().enumerate() {
            let owner = Owner::Object(10 + index as u16);
            let stars = self.stars(layout, index);
            for (k, &(x, y)) in stars.iter().enumerate() {
                let star = if k < part.decisions {
                    Cell::tiled('+', (DARK, 0.85), (PALE, 0.85), true, owner)
                } else {
                    Cell::glyph('o', MUTED, 0.55, owner)
                };
                buf.set(x, y, star);
            }
            let halo = Cell::tiled(' ', (MUTED, 0.0), (mix(PALE, LAV, 0.5), 0.10), false, owner);
            for &(x, y) in &stars {
                for dx in [-1, 1] {
                    if !stars.contains(&(x + dx, y)) {
                        buf.set(x + dx, y, halo);
                    }
                }
            }
            let stroke = Cell::glyph(' ', MUTED, 0.40, owner);
            for pair in stars.windows(2) {
                buf.put_line(pair[0], pair[1], stroke);
            }
        }
    }

    fn flows(&self, layout: &Layout, t: f64, buf: &mut CellBuf) {
        let height = (layout.bottom - layout.top) as f64 / REF_SKY_ROWS;
        for (index, &(from, to)) in self.flows.iter().enumerate() {
            let from_stars = self.stars(layout, from);
            let a = from_stars[index % from_stars.len()];
            let b = self.stars(layout, to)[0];
            let rise = (4.0 + 3.0 * index as f64) * height;
            let mut path: Vec<(i64, i64)> = Vec::new();
            for j in 0..=60 {
                let k = f64::from(j) / 60.0;
                let x = a.0 as f64 + (b.0 - a.0) as f64 * k;
                let y =
                    a.1 as f64 + (b.1 - a.1) as f64 * k - (std::f64::consts::PI * k).sin() * rise;
                let point = (x.round() as i64, y.round() as i64);
                if !path.contains(&point) {
                    path.push(point);
                }
            }
            if path.len() < 3 {
                continue;
            }
            for (j, &(x, y)) in path[1..path.len() - 1].iter().enumerate() {
                if j % 2 == 0 {
                    buf.set_if_blank(x, y, Cell::glyph('.', LAV, 0.30, Owner::Ambient));
                }
            }
            let head = (t / COMET_SECONDS + index as f64 / 3.0) % 1.0;
            let at = (head * (path.len() - 1) as f64) as usize;
            let owner = Owner::Object(20 + index as u16);
            for k in 0..TAIL {
                let Some(j) = at.checked_sub(k).filter(|&j| j > 0 && j < path.len() - 1) else {
                    continue;
                };
                let alpha = 0.9 * (1.0 - k as f64 / TAIL as f64);
                let (x, y) = path[j];
                let cell = match k {
                    0 => Cell::tiled('*', (DARK, 0.8), (GLOW, alpha), true, owner),
                    1 | 2 => Cell::glyph(':', AMBER, alpha, owner),
                    _ => Cell::glyph('.', AMBER, alpha, owner),
                };
                buf.set(x, y, cell);
            }
        }
    }

    fn new_stars(&self, layout: &Layout, t: f64, buf: &mut CellBuf) {
        for (index, &star) in NEW_STARS.iter().take(self.new).enumerate() {
            let (x, y) = layout.at(star);
            let twinkle = 0.6 + 0.4 * (t * 1.3 + index as f64 * 1.7).sin();
            let owner = Owner::Object(30 + index as u16);
            buf.set(
                x,
                y,
                Cell::tiled(
                    '*',
                    (DARK, 0.75),
                    (AMBER, 0.55 + 0.35 * twinkle),
                    true,
                    owner,
                ),
            );
        }
    }

    fn mascot(cols: usize, rows: usize, t: f64, buf: &mut CellBuf) {
        let mc = (cols - PEAK_FROM_RIGHT) as i64;
        let top = (mc + 2..mc + 9)
            .map(|cx| Self::ridge(cols, rows, cx))
            .min()
            .unwrap_or(rows as i64);
        buf.put_mascot(mc, top - MASCOT_ROWS as i64 + 1, t, -1, Owner::Object(0));
    }
}

impl SceneLayer for Sky {
    fn min_size(&self) -> (usize, usize) {
        (MIN_COLS, MIN_ROWS)
    }

    fn fade_top(&self) -> usize {
        FADE_TOP
    }

    fn cells(&self, t: f64, buf: &mut CellBuf) {
        let (cols, rows) = (buf.cols(), buf.rows());
        let layout = Layout::of(cols, rows);
        Self::ambient(cols, rows, t, buf);
        self.constellations(&layout, buf);
        self.flows(&layout, t, buf);
        self.new_stars(&layout, t, buf);
        if Self::has_hill(rows) {
            Self::mascot(cols, rows, t, buf);
        }
    }

    fn labels(&self, cols: usize, rows: usize) -> Vec<SceneLabel> {
        let layout = Layout::of(cols, rows);
        self.parts
            .iter()
            .enumerate()
            .map(|(index, part)| {
                let fits = part.label.chars().count() + 2 <= cols / 3;
                let texts = if fits {
                    vec![part.label.clone(), part.name.clone()]
                } else {
                    vec![part.name.clone()]
                };
                SceneLabel {
                    at: layout.at(CONSTELLATIONS[index].1),
                    texts,
                    color: (MUTED, 0.70),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::scene::frame;
    use crate::ui::scene::tests::assert_never_clipped;

    fn part(name: &str, decisions: usize) -> SkyPart {
        SkyPart {
            name: name.into(),
            decisions,
            label: format!("{name} · {decisions} decisões"),
        }
    }

    fn sky() -> Sky {
        Sky::new(
            vec![
                part("ai-provider", 1),
                part("application", 1),
                part("storage-sqlite", 2),
            ],
            vec![(0, 1), (1, 2), (0, 2)],
            5,
        )
    }

    #[test]
    fn scene_objects_are_never_clipped() {
        assert_never_clipped(&sky(), (40, 170), (8, 50));
    }

    #[test]
    fn the_sky_goes_under_its_minimum() {
        assert!(frame(&sky(), 2.4, 47, 30).is_none());
        assert!(frame(&sky(), 2.4, 120, 11).is_none());
        assert!(frame(&sky(), 2.4, 48, 12).is_some());
    }

    #[test]
    fn the_hill_and_the_milky_way_follow_the_size() {
        assert!(!Sky::has_hill(23) && Sky::has_hill(24));
        assert!(!Sky::has_milky_way(71) && Sky::has_milky_way(72));
        let low = frame(&sky(), 2.4, 120, 20).unwrap();
        assert!(low.cells.iter().all(|cell| cell.owner != Owner::Object(0)));
        let tall = frame(&sky(), 2.4, 120, 36).unwrap();
        assert!(tall.cells.iter().any(|cell| cell.owner == Owner::Object(0)));
    }

    #[test]
    fn a_label_shortens_to_the_part_name_on_a_narrow_sky() {
        let wide = sky().labels(150, 36);
        assert_eq!(wide[0].texts[0], "ai-provider · 1 decisões");
        let narrow = sky().labels(60, 36);
        assert_eq!(narrow[0].texts, vec!["ai-provider".to_owned()]);
    }

    #[test]
    fn only_three_parts_and_their_flows_are_drawn() {
        let sky = Sky::new(
            (0..5).map(|i| part(&format!("p{i}"), i)).collect(),
            vec![(0, 4), (1, 1), (2, 0)],
            9,
        );
        assert_eq!(sky.parts.len(), 3);
        assert_eq!(sky.flows, vec![(2, 0)]);
        assert_eq!(sky.new, NEW_STARS.len());
    }
}
