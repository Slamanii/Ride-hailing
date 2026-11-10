use jsonwebtoken::{ decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation };
use serde::{ Deserialize, Serialize };
use sha2::{ Digest, Sha256 };
use std::env;
use uuid::Uuid;
use crate::api::errors::ApiError;
use crate::api::riders::{ ItemDetails, RideType, same_place };
use crate::services::pricing::GeoPoint;

// Holds Zazu to what its preflight was answered for. The preflight signs the rider, route, ride
// type and items into a token; Zazu's ride request must send it back and match. Signed with
// ASAP_WEBHOOK_SECRET, so nothing is stored and it survives a restart. Good for a day, long
// enough for the customer to pay and for Zazu's retries of the same order.

const TOKEN_HOURS: i64 = 24;

#[derive(Serialize, Deserialize)]
struct Claims {
    rider_id: Uuid,
    pick_up: (f64, f64),
    drop_off: (f64, f64),
    ride_type: RideType,
    items: String,
    exp: usize,
}

// The same items in any order give the same value. image_url is left out: a photo added after
// the preflight doesn't change what's being carried.
fn items_fingerprint(items: &[ItemDetails]) -> String {
    let mut lines: Vec<String> = items
        .iter()
        .map(|item| format!(
            "{}|{}|{:?}|{}|{}|{}",
            item.name.trim(), item.price, item.dimensions, item.quantity, item.weight,
            item.package_type.as_deref().unwrap_or("").trim().to_ascii_lowercase(),
        ))
        .collect();
    lines.sort();
    hex::encode(Sha256::digest(lines.join("\n").as_bytes()))
}

fn sign(secret: &str, rider_id: Uuid, pick_up: &GeoPoint, drop_off: &GeoPoint, ride_type: &RideType, items: &[ItemDetails]) -> Result<String, ApiError> {
    let claims = Claims {
        rider_id,
        pick_up: (pick_up.lat, pick_up.lng),
        drop_off: (drop_off.lat, drop_off.lng),
        ride_type: ride_type.clone(),
        items: items_fingerprint(items),
        exp: (chrono::Utc::now() + chrono::Duration::hours(TOKEN_HOURS)).timestamp() as usize,
    };
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(secret.as_bytes()))
        .map_err(|e| ApiError::Internal(format!("Could not sign the preflight: {}", e)))
}

fn verify(secret: &str, token: &str, rider_id: Uuid, pick_up: &GeoPoint, drop_off: &GeoPoint, ride_type: &RideType, items: &[ItemDetails]) -> Result<(), ApiError> {
    let claims = decode::<Claims>(token, &DecodingKey::from_secret(secret.as_bytes()), &Validation::new(Algorithm::HS256))
        .map_err(|_| ApiError::Conflict("preflight_token is invalid or expired; run the preflight again".into()))?
        .claims;

    let at = |(lat, lng): (f64, f64)| Some(GeoPoint { lat, lng, name: None });
    let differs = if claims.rider_id != rider_id {
        Some("rider_id")
    } else if !same_place(at(claims.pick_up), pick_up) {
        Some("pick_up")
    } else if !same_place(at(claims.drop_off), drop_off) {
        Some("drop_off")
    } else if claims.ride_type != *ride_type {
        Some("ride_type")
    } else if claims.items != items_fingerprint(items) {
        Some("items")
    } else {
        None
    };
    match differs {
        Some(field) => Err(ApiError::Conflict(format!("{} differs from the preflight", field))),
        None => Ok(()),
    }
}

fn secret() -> Result<String, ApiError> {
    env::var("ASAP_WEBHOOK_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::Internal("ASAP_WEBHOOK_SECRET is not set".into()))
}

pub fn issue(rider_id: Uuid, pick_up: &GeoPoint, drop_off: &GeoPoint, ride_type: &RideType, items: &[ItemDetails]) -> Result<String, ApiError> {
    sign(&secret()?, rider_id, pick_up, drop_off, ride_type, items)
}

pub fn check(token: Option<&str>, rider_id: Uuid, pick_up: &GeoPoint, drop_off: &GeoPoint, ride_type: &RideType, items: &[ItemDetails]) -> Result<(), ApiError> {
    let token = token.map(str::trim).filter(|t| !t.is_empty())
        .ok_or_else(|| ApiError::BadRequest("preflight_token is required for Zazu orders".into()))?;
    verify(&secret()?, token, rider_id, pick_up, drop_off, ride_type, items)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret";

    fn point(lat: f64) -> GeoPoint {
        GeoPoint { lat, lng: 7.4, name: None }
    }

    fn item(name: &str, package_type: Option<&str>) -> ItemDetails {
        ItemDetails {
            name: name.into(), price: 5000.0, dimensions: (10.0, 10.0, 10.0), quantity: 1, weight: 1.0,
            image_url: None, package_type: package_type.map(Into::into),
        }
    }

    fn token(rider: Uuid, items: &[ItemDetails]) -> String {
        sign(SECRET, rider, &point(9.0), &point(9.1), &RideType::ASAP, items).ok().unwrap()
    }

    #[test]
    fn the_same_request_passes_whatever_the_item_order() {
        let rider = Uuid::new_v4();
        let items = [item("Phone", Some("Electronics")), item("Shoe", None)];
        let reordered = [item("Shoe", None), item("Phone", Some("electronics"))];
        let sent = token(rider, &items);
        assert!(verify(SECRET, &sent, rider, &point(9.0), &point(9.1), &RideType::ASAP, &reordered).is_ok());
    }

    #[test]
    fn a_changed_request_is_refused() {
        let rider = Uuid::new_v4();
        let items = [item("Phone", Some("Electronics"))];
        let sent = token(rider, &items);
        assert!(verify(SECRET, &sent, Uuid::new_v4(), &point(9.0), &point(9.1), &RideType::ASAP, &items).is_err());
        assert!(verify(SECRET, &sent, rider, &point(9.5), &point(9.1), &RideType::ASAP, &items).is_err());
        assert!(verify(SECRET, &sent, rider, &point(9.0), &point(9.5), &RideType::ASAP, &items).is_err());
        assert!(verify(SECRET, &sent, rider, &point(9.0), &point(9.1), &RideType::ASAPEXPRESS, &items).is_err());
        assert!(verify(SECRET, &sent, rider, &point(9.0), &point(9.1), &RideType::ASAP, &[item("Laptop", Some("Electronics"))]).is_err());
    }

    #[test]
    fn a_token_signed_with_another_secret_is_refused() {
        let rider = Uuid::new_v4();
        let items = [item("Phone", None)];
        let sent = token(rider, &items);
        assert!(verify("other", &sent, rider, &point(9.0), &point(9.1), &RideType::ASAP, &items).is_err());
    }
}
