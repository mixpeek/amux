//! The name of the place a photo was taken, from its coordinates, worked out
//! here: where someone has been is never sent anywhere to be named.
//!
//! Reads `~/.amux/photos/places.tsv` (`lat, lon, name` per line, largest place
//! first), which `scripts/photos/build_places.py` makes from GeoNames. With no
//! file, photos keep their coordinates and have no place name.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

/// Farther than this from any listed city, a photo has no place name.
const REACH_KM: f64 = 40.0;

pub struct Places {
    /// Cities by the whole degree they are in.
    cells: HashMap<(i32, i32), Vec<(f64, f64, String)>>,
}

fn km(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la, lb) = (a.0.to_radians(), b.0.to_radians());
    let (dy, dx) = ((lb - la) / 2.0, ((b.1 - a.1).to_radians()) / 2.0);
    let h = dy.sin().powi(2) + la.cos() * lb.cos() * dx.sin().powi(2);
    12742.0 * h.sqrt().min(1.0).asin()
}

impl Places {
    pub fn read(path: &Path) -> Option<Places> {
        let raw = std::fs::read_to_string(path).ok()?;
        let mut cells: HashMap<(i32, i32), Vec<(f64, f64, String)>> = HashMap::new();
        for line in raw.lines() {
            let mut p = line.splitn(3, '\t');
            let (Some(lat), Some(lon), Some(name)) = (p.next().and_then(|x| x.parse::<f64>().ok()), p.next().and_then(|x| x.parse::<f64>().ok()), p.next()) else { continue };
            if name.is_empty() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) { continue; }
            cells.entry((lat.floor() as i32, lon.floor() as i32)).or_default().push((lat, lon, name.to_string()));
        }
        (!cells.is_empty()).then_some(Places { cells })
    }

    /// The nearest listed city within reach.
    pub fn name(&self, lat: f64, lon: f64) -> Option<&str> {
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) { return None; }
        // A degree east is short near the poles: look as many cells away as the reach covers.
        let wide = (REACH_KM / (111.0 * lat.to_radians().cos().max(0.05))).ceil() as i32;
        let (y, x) = (lat.floor() as i32, lon.floor() as i32);
        let mut best: Option<(f64, &str)> = None;
        for cy in y - 1..=y + 1 {
            for cx in x - wide..=x + wide {
                let around = (cx + 180).rem_euclid(360) - 180;
                for (la, lo, name) in self.cells.get(&(cy, around)).into_iter().flatten() {
                    let d = km((lat, lon), (*la, *lo));
                    if d <= REACH_KM && best.is_none_or(|(b, _)| d < b) { best = Some((d, name)); }
                }
            }
        }
        best.map(|(_, n)| n)
    }

    /// Name the items that have coordinates and no place of their own.
    pub fn fill(&self, items: &mut [Value]) {
        for i in items {
            if i["place"].as_str().is_some_and(|p| !p.is_empty()) { continue; }
            let (Some(lat), Some(lon)) = (i["lat"].as_f64(), i["lon"].as_f64()) else { continue };
            if let Some(n) = self.name(lat, lon) { i["place"] = json!(n); }
        }
    }
}

/// The table at `path`, read again when the file changes.
pub fn table(path: &Path) -> Option<std::sync::Arc<Places>> {
    type Held = Option<(std::path::PathBuf, std::time::SystemTime, std::sync::Arc<Places>)>;
    static HELD: std::sync::Mutex<Held> = std::sync::Mutex::new(None);
    let at = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((p, t, v)) = held.as_ref() {
        if p == path && *t == at { return Some(v.clone()); }
    }
    let v = std::sync::Arc::new(Places::read(path)?);
    *held = Some((path.to_path_buf(), at, v.clone()));
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_is_named_by_the_nearest_city_in_reach_and_keeps_a_name_it_has() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("places.tsv");
        assert!(table(&f).is_none(), "no file, no names");
        std::fs::write(&f, "38.7167\t-9.1333\tLisbon, Portugal\n38.6979\t-9.4215\tCascais, Portugal\n-16.8\t179.99\tEast, Fiji\nbad\tline\n").unwrap();
        let p = table(&f).unwrap();
        assert_eq!(p.name(38.70, -9.41), Some("Cascais, Portugal"));
        assert_eq!(p.name(38.72, -9.14), Some("Lisbon, Portugal"));
        assert_eq!(p.name(-16.8, -179.95), Some("East, Fiji"), "across the date line");
        assert_eq!((p.name(0.0, -30.0), p.name(91.0, 0.0), p.name(f64::NAN, 0.0)), (None, None, None));
        let mut items = vec![json!({"lat": 38.72, "lon": -9.14, "place": null}), json!({"lat": 38.72, "lon": -9.14, "place": "Home"}), json!({"lat": null, "lon": null, "place": null})];
        p.fill(&mut items);
        assert_eq!(items.iter().map(|i| i["place"].clone()).collect::<Vec<_>>(), [json!("Lisbon, Portugal"), json!("Home"), Value::Null]);
    }
}
