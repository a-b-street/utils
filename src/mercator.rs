use geo::{BoundingRect, Coord, LineString, MapCoords, MapCoordsInPlace, Rect};
use geojson::{Feature, Geometry, GeometryValue};
use serde::{Deserialize, Serialize};

/// Projects WGS84 points onto a Euclidean plane, using a Transverse Mercator projection centered on
/// some study area. The top-left is (0, 0) and grows to the right and down (screen-drawing order,
/// not Cartesian), with units of meters.
///
/// Distances are accurate to about 0.1% for areas up to 800km wide from east to west. The
/// north-south extent doesn't matter. Error grows with the square of the width.
///
/// A WGS84 bounding box doesn't become a rectangle when projected. `width` and `height` describe
/// the smallest rectangle containing it, so `wgs84_bounds` corners aren't exactly at the corners
/// of that rectangle.
#[derive(Clone, Serialize, Deserialize)]
pub struct Mercator {
    pub wgs84_bounds: Rect,
    pub width: f64,
    pub height: f64,

    projection: TransverseMercator,
    /// The easting of x = 0
    west: f64,
    /// The northing of y = 0
    north: f64,
}

impl Mercator {
    // TODO The API is kind of annoying, or wasteful. Do builder style.
    /// Create a boundary covering some geometry
    pub fn from<T: BoundingRect<f64>>(geometry: T) -> Option<Self> {
        let wgs84_bounds = geometry.bounding_rect().into()?;
        let projection = TransverseMercator::covering(wgs84_bounds);

        // Along the top and bottom edges, the extreme northings are in the center or at the
        // corners. The extreme eastings are wherever the box is closest to the equator.
        let (min, max) = (wgs84_bounds.min(), wgs84_bounds.max());
        let mut extremes = Vec::new();
        for lon in [min.x, projection.central_meridian, max.x] {
            for lat in [min.y, closest_to_equator(wgs84_bounds), max.y] {
                extremes.push(projection.project(Coord { x: lon, y: lat }));
            }
        }
        let projected_bounds = LineString::new(extremes).bounding_rect().unwrap();

        Some(Self {
            wgs84_bounds,
            width: projected_bounds.width(),
            height: projected_bounds.height(),
            projection,
            west: projected_bounds.min().x,
            north: projected_bounds.max().y,
        })
    }

    pub fn pt_to_mercator(&self, pt: Coord) -> Coord {
        let projected = self.projection.project(pt);
        // Invert y, so that the northernmost point is 0
        Coord {
            x: projected.x - self.west,
            y: self.north - projected.y,
        }
    }

    pub fn pt_to_wgs84(&self, pt: Coord) -> Coord {
        let wgs84 = self.projection.unproject(Coord {
            x: pt.x + self.west,
            y: self.north - pt.y,
        });
        Coord {
            x: trim_lon_lat(wgs84.x),
            y: trim_lon_lat(wgs84.y),
        }
    }

    pub fn to_mercator<G: MapCoords<f64, f64, Output = G>>(&self, geom: &G) -> G {
        geom.map_coords(|pt| self.pt_to_mercator(pt))
    }

    pub fn to_wgs84<G: MapCoords<f64, f64, Output = G>>(&self, geom: &G) -> G {
        geom.map_coords(|pt| self.pt_to_wgs84(pt))
    }

    pub fn to_wgs84_gj<G: MapCoords<f64, f64, Output = G>>(&self, geom: &G) -> Feature
    where
        GeometryValue: for<'a> From<&'a G>,
    {
        Feature::from(Geometry::from(GeometryValue::from(&self.to_wgs84(geom))))
    }

    pub fn to_mercator_in_place<G: MapCoordsInPlace<f64>>(&self, geom: &mut G) {
        geom.map_coords_in_place(|pt| self.pt_to_mercator(pt));
    }

    pub fn to_wgs84_in_place<G: MapCoordsInPlace<f64>>(&self, geom: &mut G) {
        geom.map_coords_in_place(|pt| self.pt_to_wgs84(pt));
    }
}

// The WGS84 ellipsoid
const SEMI_MAJOR_AXIS: f64 = 6378137.0;
const FLATTENING: f64 = 1.0 / 298.257223563;
/// Third flattening
const N: f64 = FLATTENING / (2.0 - FLATTENING);
const N2: f64 = N * N;
const N3: f64 = N2 * N;
/// Radius of a circle with the same circumference as a meridian
const RECTIFYING_RADIUS: f64 = SEMI_MAJOR_AXIS / (1.0 + N) * (1.0 + N2 / 4.0 + N2 * N2 / 64.0);

// Coefficients of the Krüger series, up to N^3. All of them are listed at
// https://en.wikipedia.org/wiki/Universal_Transverse_Mercator_coordinate_system#Simplified_formulae.
// ALPHA and BETA are also equations 35 and 36 of Karney 2011, "Transverse Mercator with an accuracy
// of a few nanometers", https://arxiv.org/abs/1002.1417. PROJ uses the same series up to N^6, naming
// these gtu, utg (with opposite signs), and cgb:
// https://github.com/OSGeo/PROJ/blob/master/src/projections/tmerc.cpp
const ALPHA: [f64; 3] = [
    N / 2.0 - 2.0 / 3.0 * N2 + 5.0 / 16.0 * N3,
    13.0 / 48.0 * N2 - 3.0 / 5.0 * N3,
    61.0 / 240.0 * N3,
];
const BETA: [f64; 3] = [
    N / 2.0 - 2.0 / 3.0 * N2 + 37.0 / 96.0 * N3,
    1.0 / 48.0 * N2 + 1.0 / 15.0 * N3,
    17.0 / 480.0 * N3,
];
const DELTA: [f64; 3] = [
    2.0 * N - 2.0 / 3.0 * N2 - 2.0 * N3,
    7.0 / 3.0 * N2 - 8.0 / 5.0 * N3,
    56.0 / 15.0 * N3,
];

/// Outputs (easting, northing) in meters, relative to the central meridian and equator. Only valid
/// well within 90 degrees of the central meridian.
#[derive(Clone, Serialize, Deserialize)]
struct TransverseMercator {
    /// Longitude in degrees
    central_meridian: f64,
    /// Distances along the central meridian are multiplied by this
    scale: f64,
}

impl TransverseMercator {
    fn covering(wgs84_bounds: Rect) -> Self {
        let mut projection = Self {
            central_meridian: wgs84_bounds.center().x,
            scale: 1.0,
        };
        // Distances at some easting are too long by a factor of about 1 + (easting / radius)^2 / 2.
        // Shrink everything by half of the worst case, so the error is split evenly between the
        // center and the edges.
        let max_easting = projection
            .project(Coord {
                x: wgs84_bounds.max().x,
                y: closest_to_equator(wgs84_bounds),
            })
            .x;
        projection.scale = 1.0 - (max_easting / RECTIFYING_RADIUS).powi(2) / 4.0;
        projection
    }

    fn project(&self, pt: Coord) -> Coord {
        let eccentricity = (FLATTENING * (2.0 - FLATTENING)).sqrt();
        let sin_lat = pt.y.to_radians().sin();
        let (sin_lon, cos_lon) = (pt.x - self.central_meridian).to_radians().sin_cos();

        // Tangent of the conformal latitude
        let t = (sin_lat.atanh() - eccentricity * (eccentricity * sin_lat).atanh()).sinh();
        let xi = t.atan2(cos_lon);
        let eta = (sin_lon / t.hypot(1.0)).atanh();

        let (xi_correction, eta_correction) = sine_series(ALPHA, xi, eta);
        Coord {
            x: self.scale * RECTIFYING_RADIUS * (eta + eta_correction),
            y: self.scale * RECTIFYING_RADIUS * (xi + xi_correction),
        }
    }

    fn unproject(&self, pt: Coord) -> Coord {
        let xi = pt.y / (self.scale * RECTIFYING_RADIUS);
        let eta = pt.x / (self.scale * RECTIFYING_RADIUS);

        let (xi_correction, eta_correction) = sine_series(BETA, xi, eta);
        let xi = xi - xi_correction;
        let eta = eta - eta_correction;

        let conformal_lat = (xi.sin() / eta.cosh()).asin();
        let lat = conformal_lat + sine_series(DELTA, conformal_lat, 0.0).0;
        let lon = eta.sinh().atan2(xi.cos());
        Coord {
            x: self.central_meridian + lon.to_degrees(),
            y: lat.to_degrees(),
        }
    }
}

/// Calculates the sum of `coefficients[j - 1] * sin(2 * j * z)`, where `z = xi + eta * i` is a
/// complex number. Returns the real and imaginary parts.
///
/// This uses Clenshaw's algorithm (https://en.wikipedia.org/wiki/Clenshaw_algorithm), to only call
/// trig functions once. It's equivalent to `clenS` in PROJ
/// (https://github.com/OSGeo/PROJ/blob/master/src/projections/tmerc.cpp) and `clens_cplx` in
/// proj4rs (https://github.com/3liz/proj4rs/blob/main/proj4rs/src/projections/etmerc.rs).
fn sine_series(coefficients: [f64; 3], xi: f64, eta: f64) -> (f64, f64) {
    let [c1, c2, c3] = coefficients;
    let (sin, cos) = (2.0 * xi).sin_cos();
    let (sinh, cosh) = ((2.0 * eta).sinh(), (2.0 * eta).cosh());
    let sin_2z = (sin * cosh, cos * sinh);
    let two_cos_2z = (2.0 * cos * cosh, -2.0 * sin * sinh);

    let b2 = (c2 + two_cos_2z.0 * c3, two_cos_2z.1 * c3);
    let product = complex_multiply(two_cos_2z, b2);
    let b1 = (c1 - c3 + product.0, product.1);
    complex_multiply(sin_2z, b1)
}

fn complex_multiply(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 * b.0 - a.1 * b.1, a.0 * b.1 + a.1 * b.0)
}

/// The latitude within the bounds closest to 0
fn closest_to_equator(wgs84_bounds: Rect) -> f64 {
    0.0_f64.clamp(wgs84_bounds.min().y, wgs84_bounds.max().y)
}

// Per https://datatracker.ietf.org/doc/html/rfc7946#section-11.2, 6 decimal places (10cm) is
// plenty of precision
fn trim_lon_lat(x: f64) -> f64 {
    (x * 10e6).round() / 10e6
}

#[cfg(test)]
mod tests {
    use geo::{Distance, Euclidean, Geodesic, Point};
    use proj::Proj;

    use super::*;

    /// (name, bounds, max percent error for distances)
    fn study_areas() -> Vec<(&'static str, Rect, f64)> {
        let rect = |x1, y1, x2, y2| Rect::new(Coord { x: x1, y: y1 }, Coord { x: x2, y: y2 });
        vec![
            ("Bristol", rect(-2.75, 51.39, -2.45, 51.55), 0.001),
            ("Northern Ireland", rect(-8.2, 54.0, -5.4, 55.35), 0.01),
            ("Scotland", rect(-8.65, 54.62, -0.7, 60.87), 0.05),
            ("England", rect(-6.5, 49.8, 1.85, 55.85), 0.06),
            ("Great Britain", rect(-8.65, 49.8, 1.85, 60.87), 0.1),
            // Other hemispheres. The grid of test points needs to include the equator, where Ecuador is
            // widest.
            ("Tasmania", rect(144.5, -43.7, 148.5, -40.5), 0.02),
            ("Ecuador", rect(-81.1, -4.5, -75.2, 1.5), 0.08),
        ]
    }

    /// Evenly spaced points covering the bounds, including the edges
    fn grid(bounds: Rect) -> Vec<Coord> {
        let steps = 20;
        let mut points = Vec::new();
        for i in 0..=steps {
            for j in 0..=steps {
                points.push(Coord {
                    x: bounds.min().x + bounds.width() * (i as f64) / (steps as f64),
                    y: bounds.min().y + bounds.height() * (j as f64) / (steps as f64),
                });
            }
        }
        points
    }

    #[test]
    fn test_matches_proj() {
        for (name, bounds, _) in study_areas() {
            let mercator = Mercator::from(bounds).unwrap();
            let proj = Proj::new(&format!(
                "+proj=tmerc +lat_0=0 +lon_0={} +k_0={} +x_0=0 +y_0=0 +ellps=WGS84 +units=m",
                mercator.projection.central_meridian, mercator.projection.scale
            ))
            .unwrap();

            for pt in grid(bounds) {
                let ours = mercator.projection.project(pt);
                let radians = Point::new(pt.x.to_radians(), pt.y.to_radians());
                let theirs: Coord = proj.project(radians, false).unwrap().into();
                let error = Euclidean.distance(ours, theirs);
                assert!(error < 0.001, "{name}: {pt:?} is {error}m away from PROJ");

                let ours = mercator.projection.unproject(theirs);
                let theirs = proj.project(Point::from(theirs), true).unwrap();
                let theirs = Point::new(theirs.x().to_degrees(), theirs.y().to_degrees());
                let error = Geodesic.distance(Point::from(ours), theirs);
                assert!(
                    error < 0.001,
                    "{name}: inverse of {pt:?} is {error}m away from PROJ"
                );
            }
        }
    }

    #[test]
    fn test_distances() {
        for (name, bounds, max_percent_error) in study_areas() {
            let mercator = Mercator::from(bounds).unwrap();
            for pt1 in grid(bounds) {
                for (dx, dy) in [(0.01, 0.0), (0.0, 0.01), (0.01, 0.006), (0.01, -0.006)] {
                    let pt2 = Coord {
                        x: pt1.x + dx,
                        y: pt1.y + dy,
                    };
                    let actual = Euclidean
                        .distance(mercator.pt_to_mercator(pt1), mercator.pt_to_mercator(pt2));
                    let expected = Geodesic.distance(Point::from(pt1), Point::from(pt2));
                    let percent_error = 100.0 * (actual / expected - 1.0).abs();
                    assert!(
                        percent_error < max_percent_error,
                        "{name}: {pt1:?} to {pt2:?} is {actual}m, not {expected}m"
                    );
                }
            }
        }
    }

    #[test]
    fn test_round_trip() {
        for (name, bounds, _) in study_areas() {
            let mercator = Mercator::from(bounds).unwrap();
            for pt in grid(bounds) {
                let result = mercator.pt_to_wgs84(mercator.pt_to_mercator(pt));
                let error = Geodesic.distance(Point::from(pt), Point::from(result));
                // pt_to_wgs84 rounds to about 1cm
                assert!(error < 0.01, "{name}: {pt:?} became {result:?}");
            }
        }
    }

    #[test]
    fn test_size() {
        for (name, bounds, _) in study_areas() {
            let mercator = Mercator::from(bounds).unwrap();
            let projected = LineString::new(
                grid(bounds)
                    .into_iter()
                    .map(|pt| mercator.pt_to_mercator(pt))
                    .collect(),
            );
            // Everything fits, starts at (0, 0), and there's no extra space
            let actual = projected.bounding_rect().unwrap();
            for (x, y) in [
                (actual.min().x, 0.0),
                (actual.min().y, 0.0),
                (actual.max().x, mercator.width),
                (actual.max().y, mercator.height),
            ] {
                assert!((x - y).abs() < 1e-6, "{name}: {x} != {y}");
            }

            // y grows downwards
            let center = bounds.center();
            let north = mercator.pt_to_mercator(Coord {
                x: center.x,
                y: bounds.max().y,
            });
            assert!(north.y < mercator.pt_to_mercator(center).y);
        }
    }

    #[test]
    fn test_single_point() {
        let pt = Coord { x: -2.6, y: 51.45 };
        let mercator = Mercator::from(Point::from(pt)).unwrap();
        assert_eq!(mercator.pt_to_mercator(pt), Coord { x: 0.0, y: 0.0 });
        assert_eq!(mercator.pt_to_wgs84(Coord { x: 0.0, y: 0.0 }), pt);
    }
}
