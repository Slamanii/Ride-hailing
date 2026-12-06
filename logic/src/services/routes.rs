use actix_web::web;
use diesel::prelude::*;
use diesel::sql_types::{ Integer, Text };
use serde::Deserialize;
use serde_json::{ json, Value };
use std::env;
use std::time::Duration;
use crate::api::errors::blocking;
use crate::db::DbPool;
use crate::services::pricing::{ GeoPoint, distance_between };

// Road distances from Google's Routes API, in place of the straight line (which runs over the
// lagoon and through buildings), wherever a distance is an estimate of travel:
//   route_km           pickup -> drop-off: the fare, the ETA, the ASAP/Express 15km rule. Keyed
//                      on the two points alone, so it works for a first quote, before any
//                      order or trip exists
//   road_km_from       drivers -> pickup: the preflight's "nearby" and the search radius
// Where a point is (service areas, "same place", arrival at drop-off) stays the straight line.
//   GOOGLE_MAPS_API_KEY          a server key with the Routes API enabled
//   GOOGLE_ROUTES_TRAVEL_MODE    DRIVE (default), or TWO_WHEELER where Google supports it
// Traffic isn't asked for (the cheaper tier). When Google can't answer, the straight line times
// ROAD_FACTOR is used; as a straight line is never longer than the road, it also serves as the
// free first filter for drivers, so only plausible ones cost a lookup.

const ROUTES_URL: &str = "https://routes.googleapis.com/directions/v2:computeRoutes";
const MATRIX_URL: &str = "https://routes.googleapis.com/distanceMatrix/v2:computeRouteMatrix";
// The usual city detour, for when Google can't be asked.
pub const ROAD_FACTOR: f64 = 1.3;
const GOOGLE_DAYS: i32 = 30;
const ESTIMATE_HOURS: i32 = 6;
const GOOGLE_TIMEOUT_SECS: u64 = 5;
// Drivers per matrix request (one destination each).
const MATRIX_CHUNK: usize = 25;

fn api_key() -> Result<String, String> {
    env::var("GOOGLE_MAPS_API_KEY").ok().filter(|k| !k.trim().is_empty())
        .ok_or_else(|| "GOOGLE_MAPS_API_KEY is not set".to_string())
}

fn travel_mode() -> String {
    env::var("GOOGLE_ROUTES_TRAVEL_MODE").ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty())
        .unwrap_or_else(|| "DRIVE".to_string())
}

fn lat_lng(p: &GeoPoint) -> Value {
    json!({ "location": { "latLng": { "latitude": p.lat, "longitude": p.lng } } })
}

// "123s" -> 123
fn seconds(duration: Option<&str>) -> i32 {
    duration
        .and_then(|d| d.trim_end_matches('s').parse::<f64>().ok())
        .map_or(0, |s| s.round().clamp(0.0, i32::MAX as f64) as i32)
}

async fn post(url: &str, field_mask: &str, body: &Value) -> Result<reqwest::Response, String> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(GOOGLE_TIMEOUT_SECS))
        .build()
        .map_err(|e| e.to_string())?
        .post(url)
        .header("X-Goog-Api-Key", api_key()?)
        .header("X-Goog-FieldMask", field_mask)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Google Routes: {}", e))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("Google Routes refused ({}): {}", status, text.chars().take(300).collect::<String>()));
    }
    Ok(resp)
}

// ---------- Routes (pickup -> drop-off) ----------

// Degrees to whole 1e-5 steps (about a metre): the cache key.
fn e5(degrees: f64) -> i32 {
    (degrees * 100_000.0).round() as i32
}

fn key(pick_up: &GeoPoint, drop_off: &GeoPoint) -> [i32; 4] {
    [e5(pick_up.lat), e5(pick_up.lng), e5(drop_off.lat), e5(drop_off.lng)]
}

#[derive(QueryableByName)]
struct CachedRoute {
    #[diesel(sql_type = Integer)]
    distance_m: i32,
}

fn cached(conn: &mut PgConnection, k: [i32; 4]) -> QueryResult<Option<i32>> {
    diesel::sql_query(
        "SELECT distance_m FROM back_route_cache \
          WHERE from_lat_e5 = $1 AND from_lng_e5 = $2 AND to_lat_e5 = $3 AND to_lng_e5 = $4 \
            AND ((source = 'google' AND fetched_at > now() - make_interval(days => $5)) \
              OR (source = 'estimate' AND fetched_at > now() - make_interval(hours => $6)))"
    )
    .bind::<Integer, _>(k[0]).bind::<Integer, _>(k[1]).bind::<Integer, _>(k[2]).bind::<Integer, _>(k[3])
    .bind::<Integer, _>(GOOGLE_DAYS)
    .bind::<Integer, _>(ESTIMATE_HOURS)
    .get_result::<CachedRoute>(conn)
    .optional()
    .map(|row| row.map(|r| r.distance_m))
}

fn remember(conn: &mut PgConnection, k: [i32; 4], distance_m: i32, duration_s: i32, source: &str) -> QueryResult<usize> {
    diesel::sql_query(
        "INSERT INTO back_route_cache (from_lat_e5, from_lng_e5, to_lat_e5, to_lng_e5, distance_m, duration_s, source) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (from_lat_e5, from_lng_e5, to_lat_e5, to_lng_e5) DO UPDATE \
            SET distance_m = EXCLUDED.distance_m, duration_s = EXCLUDED.duration_s, \
                source = EXCLUDED.source, fetched_at = now()"
    )
    .bind::<Integer, _>(k[0]).bind::<Integer, _>(k[1]).bind::<Integer, _>(k[2]).bind::<Integer, _>(k[3])
    .bind::<Integer, _>(distance_m)
    .bind::<Integer, _>(duration_s)
    .bind::<Text, _>(source)
    .execute(conn)
}

#[derive(Deserialize, Default)]
struct RoutesResponse {
    #[serde(default)]
    routes: Vec<Route>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Route {
    #[serde(default)]
    distance_meters: Option<i64>,
    #[serde(default)]
    duration: Option<String>,
}

// (metres, seconds) of the route Google suggests.
async fn ask_route(pick_up: &GeoPoint, drop_off: &GeoPoint) -> Result<(i32, i32), String> {
    let body = json!({
        "origin": lat_lng(pick_up),
        "destination": lat_lng(drop_off),
        "travelMode": travel_mode(),
        "routingPreference": "TRAFFIC_UNAWARE",
        "units": "METRIC",
    });
    let parsed: RoutesResponse = post(ROUTES_URL, "routes.distanceMeters,routes.duration", &body).await?
        .json().await.map_err(|e| format!("Unreadable Google Routes reply: {}", e))?;
    let route = parsed.routes.into_iter().next().ok_or("Google found no route")?;
    let metres = route.distance_meters.ok_or("Google route has no distance")?;
    Ok((metres.clamp(0, i32::MAX as i64) as i32, seconds(route.duration.as_deref())))
}

// Road km from pickup to drop-off: cached for these two points, else Google, else the straight
// line x ROAD_FACTOR (cached for ESTIMATE_HOURS, so a route keeps the price it was quoted at
// through payment). The first quote for a route asks Google and fills the cache.
pub async fn route_km(pool: &web::Data<DbPool>, pick_up: &GeoPoint, drop_off: &GeoPoint) -> f64 {
    let k = key(pick_up, drop_off);
    match blocking(pool, move |conn| Ok(cached(conn, k)?)).await {
        Ok(Some(metres)) => return metres as f64 / 1000.0,
        Ok(None) => {},
        Err(e) => eprintln!("Routes: cache lookup failed: {}", e.message()),
    }

    let (metres, secs, source) = match ask_route(pick_up, drop_off).await {
        Ok((metres, secs)) => (metres, secs, "google"),
        Err(e) => {
            eprintln!("Routes: route estimated from the straight line x{}: {}", ROAD_FACTOR, e);
            ((distance_between(pick_up, drop_off) * ROAD_FACTOR * 1000.0).round() as i32, 0, "estimate")
        }
    };
    if let Err(e) = blocking(pool, move |conn| Ok(remember(conn, k, metres, secs, source)?)).await {
        eprintln!("Routes: route not cached: {}", e.message());
    }
    metres as f64 / 1000.0
}

// ---------- Drivers ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MatrixElement {
    #[serde(default)]
    origin_index: usize,
    #[serde(default)]
    distance_meters: Option<i64>,
    #[serde(default)]
    condition: Option<String>,
}

// Road km from each origin to `to`, by origin index; f64::INFINITY where Google finds no road.
async fn ask_matrix(origins: &[GeoPoint], to: &GeoPoint) -> Result<Vec<f64>, String> {
    let body = json!({
        "origins": origins.iter().map(|o| json!({ "waypoint": lat_lng(o) })).collect::<Vec<_>>(),
        "destinations": [ { "waypoint": lat_lng(to) } ],
        "travelMode": travel_mode(),
        "routingPreference": "TRAFFIC_UNAWARE",
    });
    let elements: Vec<MatrixElement> = post(MATRIX_URL, "originIndex,distanceMeters,condition", &body).await?
        .json().await.map_err(|e| format!("Unreadable Google matrix reply: {}", e))?;

    let mut km = vec![f64::INFINITY; origins.len()];
    for element in elements {
        if element.origin_index < km.len() && element.condition.as_deref() == Some("ROUTE_EXISTS") {
            km[element.origin_index] = element.distance_meters.unwrap_or(0).max(0) as f64 / 1000.0;
        }
    }
    Ok(km)
}

// Road km from each driver's position to the pickup, in the same order. Not cached: drivers
// move. A chunk Google can't answer falls back to the straight line x ROAD_FACTOR.
pub async fn road_km_from(origins: &[GeoPoint], to: &GeoPoint) -> Vec<f64> {
    let mut km = Vec::with_capacity(origins.len());
    for chunk in origins.chunks(MATRIX_CHUNK) {
        match ask_matrix(chunk, to).await {
            Ok(found) => km.extend(found),
            Err(e) => {
                eprintln!("Routes: driver distances estimated from the straight line x{}: {}", ROAD_FACTOR, e);
                km.extend(chunk.iter().map(|o| distance_between(o, to) * ROAD_FACTOR));
            }
        }
    }
    km
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearby_points_share_a_key_only_within_a_metre() {
        let a = GeoPoint { lat: 6.524_401, lng: 3.379_204, name: None };
        let same = GeoPoint { lat: 6.524_403, lng: 3.379_201, name: None };
        let moved = GeoPoint { lat: 6.524_6, lng: 3.379_2, name: None };
        let to = GeoPoint { lat: 6.428_1, lng: 3.421_9, name: None };
        assert_eq!(key(&a, &to), key(&same, &to));
        assert_ne!(key(&a, &to), key(&moved, &to));
        // Direction matters: the way back can be a different road.
        assert_ne!(key(&a, &to), key(&to, &a));
    }

    #[test]
    fn google_replies_parse() {
        let route: RoutesResponse = serde_json::from_str(
            r#"{"routes": [{"distanceMeters": 12345, "duration": "987s"}]}"#
        ).unwrap();
        assert_eq!(route.routes[0].distance_meters, Some(12345));
        assert_eq!(seconds(route.routes[0].duration.as_deref()), 987);
        let none: RoutesResponse = serde_json::from_str("{}").unwrap();
        assert!(none.routes.is_empty());

        let matrix: Vec<MatrixElement> = serde_json::from_str(
            r#"[{"originIndex": 1, "distanceMeters": 4200, "condition": "ROUTE_EXISTS"},
                {"originIndex": 0, "condition": "ROUTE_NOT_FOUND"}]"#
        ).unwrap();
        assert_eq!(matrix[0].origin_index, 1);
        assert_eq!(matrix[1].condition.as_deref(), Some("ROUTE_NOT_FOUND"));
    }
}
