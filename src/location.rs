//! Locality choices and host-only meeting area calculation.
use crate::i18n::Locale;
use std::sync::OnceLock;

struct City {
    id: i32,
    en: &'static str,
    he: &'static str,
    #[cfg(feature = "server")]
    point: (f64, f64),
}

fn cities() -> &'static [City] {
    static CITIES: OnceLock<Vec<City>> = OnceLock::new();
    CITIES.get_or_init(|| {
        include_str!("../assets/data/travel-cities.tsv")
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                City {
                    id: fields.next().unwrap().parse().unwrap(),
                    en: fields.next().unwrap(),
                    he: fields.next().unwrap(),
                    #[cfg(feature = "server")]
                    point: {
                        // Equirectangular projection at Israel's central latitude.
                        // In this bounded region, a constant longitude scale is
                        // sufficient for a city-level straight-line suggestion.
                        let lat = fields.next().unwrap().parse::<f64>().unwrap();
                        let lon = fields.next().unwrap().parse::<f64>().unwrap();
                        ((lon - 35.0) * 31.5_f64.to_radians().cos(), lat - 31.5)
                    },
                }
            })
            .collect()
    })
}

impl City {
    fn name(&self, locale: Locale) -> &'static str {
        match locale {
            Locale::EnUs => self.en,
            Locale::HeIl => self.he,
        }
    }
}

fn city(id: i32) -> Option<&'static City> {
    let list = cities();
    list.binary_search_by_key(&id, |c| c.id)
        .ok()
        .map(|i| &list[i])
}

pub fn city_name(id: i32, locale: Locale) -> Option<&'static str> {
    city(id).map(|c| c.name(locale))
}

pub fn city_options(locale: Locale, empty: &str) -> Vec<(String, String)> {
    let mut options: Vec<_> = cities().iter().map(|c| (c.id, c.name(locale))).collect();
    options.sort_unstable_by_key(|(_, name)| *name);
    std::iter::once((String::new(), empty.to_owned()))
        .chain(
            options
                .into_iter()
                .map(|(id, name)| (id.to_string(), name.to_owned())),
        )
        .collect()
}

pub const MIN_REPLIES: usize = 3;

#[cfg(feature = "server")]
pub fn valid_city(id: i32) -> bool {
    city(id).is_some()
}

#[cfg(feature = "server")]
pub fn suggest(origins: &[i32]) -> Option<i32> {
    let points: Vec<_> = origins
        .iter()
        .filter_map(|&id| city(id).map(|c| c.point))
        .collect();
    if points.len() < MIN_REPLIES {
        return None;
    }
    let center = median(&points);
    cities()
        .iter()
        .min_by(|a, b| distance(a.point, center).total_cmp(&distance(b.point, center)))
        .map(|c| c.id)
}

#[cfg(feature = "server")]
fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Modified Weiszfeld iteration. When the iterate hits an input, use its
/// coincident weight to test for optimality instead of dividing by zero.
#[cfg(feature = "server")]
fn median(points: &[(f64, f64)]) -> (f64, f64) {
    const EPS: f64 = 1e-9;
    let count = points.len() as f64;
    let mut at = (
        points.iter().map(|p| p.0).sum::<f64>() / count,
        points.iter().map(|p| p.1).sum::<f64>() / count,
    );
    for _ in 0..256 {
        let (mut rx, mut ry, mut weights, mut coincident) = (0.0_f64, 0.0_f64, 0.0, 0.0);
        for &p in points {
            let d = distance(p, at);
            if d < EPS {
                coincident += 1.0;
            } else {
                rx += (p.0 - at.0) / d;
                ry += (p.1 - at.1) / d;
                weights += 1.0 / d;
            }
        }
        let residual = rx.hypot(ry);
        if residual <= coincident || weights == 0.0 {
            break;
        }
        let scale = (1.0 - coincident / residual) / weights;
        let next = (at.0 + rx * scale, at.1 + ry * scale);
        if distance(at, next) < EPS {
            return next;
        }
        at = next;
    }
    at
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_stable_unique_ids_and_bilingual_labels() {
        assert!(cities().windows(2).all(|w| w[0].id < w[1].id));
        assert!(
            cities()
                .iter()
                .all(|c| !c.en.is_empty() && !c.he.is_empty())
        );
        assert_eq!(city_name(293918, Locale::HeIl), Some("פתח תקווה"));
        assert_eq!(city_name(293918, Locale::EnUs), Some("Petah Tikva"));
    }

    #[test]
    fn enough_attending_invites_are_required_and_one_outlier_does_not_dominate() {
        const RAMAT_GAN: i32 = 293788;
        const EILAT: i32 = 295277;
        assert_eq!(suggest(&[RAMAT_GAN, EILAT, 0]), None);
        assert_eq!(suggest(&[RAMAT_GAN, RAMAT_GAN, EILAT]), Some(RAMAT_GAN));
        assert_eq!(suggest(&[RAMAT_GAN; 3]), Some(RAMAT_GAN));
    }

    #[test]
    fn finds_the_median_of_a_non_collinear_triangle() {
        let center = median(&[(0.0, 0.0), (2.0, 0.0), (1.0, 3.0_f64.sqrt())]);
        assert!(distance(center, (1.0, 1.0 / 3.0_f64.sqrt())) < 1e-7);
        assert!(distance(median(&[(-1.0, 0.0), (0.0, 0.0), (1.0, 0.0)]), (0.0, 0.0)) < 1e-7);
    }
}
