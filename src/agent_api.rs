//! JSON API for assistants and scripts (`/api/v1/*`, spec at `/api`). Everything is read from the
//! local archive, so past days NTFY no longer returns are included; it is refreshed hourly (see
//! `last_sync` in `/api/v1/status`, and `POST /api/sync` to refresh now). The only write is choosing
//! a dish for a meal that can still be changed. The MCP server (`mcp.rs`) exposes the same functions
//! as tools.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use chrono::{Datelike, NaiveDate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::{ArchivedMeal, DishHistory};
use crate::{AppError, Shared, archive};

pub const OPENAPI: &str = include_str!("openapi.json");
/// Longest range one request may ask for.
const MAX_RANGE_DAYS: i64 = 400;
pub const DEFAULT_PAST_DAYS: u64 = 7;
pub const DEFAULT_FUTURE_DAYS: u64 = 14;
const TOP_DISHES: usize = 10;

pub async fn spec() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI)
}

#[derive(Deserialize, Default)]
pub struct RangeQuery {
    pub from: Option<String>,
    pub to: Option<String>,
    #[serde(default)]
    pub alternatives: bool,
}

fn bad_request(message: String) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, &message)
}

fn not_found(message: String) -> AppError {
    AppError::new(StatusCode::NOT_FOUND, &message)
}

pub fn parse_date(value: &str, name: &str) -> Result<NaiveDate, AppError> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| bad_request(format!("{name} must be YYYY-MM-DD, got {value:?}")))
}

fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// `from`/`to` with defaults, validated.
fn range(q: &RangeQuery, default_from: NaiveDate, default_to: NaiveDate) -> Result<(NaiveDate, NaiveDate), AppError> {
    let from = q.from.as_deref().map(|d| parse_date(d, "from")).transpose()?.unwrap_or(default_from);
    let to = q.to.as_deref().map(|d| parse_date(d, "to")).transpose()?.unwrap_or(default_to);
    if from > to {
        return Err(bad_request(format!("from ({from}) is after to ({to})")));
    }
    if (to - from).num_days() > MAX_RANGE_DAYS {
        return Err(bad_request(format!("range is limited to {MAX_RANGE_DAYS} days")));
    }
    Ok((from, to))
}

/// Absolute base URL as the client sees it (behind nginx: Host + X-Forwarded-Proto), or the
/// configured host name when the request has no Host header.
pub fn base_url(headers: &HeaderMap, hostname: &str) -> String {
    let get = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let host = get(header::HOST).unwrap_or_else(|| hostname.to_string());
    let scheme = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).unwrap_or("http");
    format!("{scheme}://{host}")
}

fn tag_values(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["tag_value"]["value"].as_str().map(str::to_string))
        .collect()
}

fn main_image(p: &Value) -> Option<&str> {
    let images = p["images"].as_array()?;
    images.iter().find(|i| i["type"] == "MAIN").or(images.first())?["id"].as_str()
}

/// What the formatting of dishes needs besides the dish itself.
struct Ctx<'a> {
    base: &'a str,
    /// Past meals per configurable product (same dish, any calorie size).
    history: &'a HashMap<u64, DishHistory>,
    /// Dishes (configurable ids) the user marked "not interested" in the planner.
    not_interested: &'a HashSet<u64>,
}

/// Dishes eaten before today count as history.
fn dish_history(db: &crate::db::Db) -> Result<HashMap<u64, DishHistory>, AppError> {
    Ok(db.dish_history(&(today() - chrono::Days::new(1)).to_string())?)
}

/// The compact dish shape used in day listings, with the user's history of the dish.
fn dish_summary(p: &Value, ctx: &Ctx) -> Value {
    let configurable = p["default_configurable_product_id"].as_u64();
    let history = configurable.and_then(|id| ctx.history.get(&id));
    json!({
        "id": p["id"],
        "name": p["name"],
        "kcal": p["calorific"],
        "protein_g": p["protein"],
        "carb_g": p["carb"],
        "fat_g": p["fat"],
        "fiber_g": p["fiber"],
        "sugar_g": p["sugar"],
        "salt_g": p["salt"],
        "weight_g": p["weight"],
        "allergens": tag_values(&p["allergens"]),
        "ntfy_rating": p["rating"],
        "times_eaten": history.map_or(0, |h| h.eaten),
        "last_eaten": history.and_then(|h| h.last_eaten.clone()),
        "your_avg_rating": history.and_then(|h| h.your_rating).map(|r| round(r, 1)),
        "not_interested": configurable.is_some_and(|id| ctx.not_interested.contains(&id)),
        "image_url": main_image(p).map(|id| format!("{}/img/{id}?r=LARGE", ctx.base)),
    })
}

fn day_status(meals: &[&ArchivedMeal], date: NaiveDate) -> &'static str {
    let statuses: Vec<&str> = meals.iter().filter_map(|m| m.status.as_deref()).collect();
    if !statuses.is_empty() && statuses.iter().all(|s| *s == "CANCELED") {
        "cancelled"
    } else if statuses.contains(&"REALIZED") {
        "delivered"
    } else if date < today() {
        // Past, but the archive never saw NTFY confirm it (it had already left the API's window).
        "past"
    } else {
        "planned"
    }
}

fn round(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    (v * f).round() / f
}

/// Sums of nutrients and prices over the meals that have a dish (cancelled meals excluded).
fn totals(meals: &[&ArchivedMeal], products: &HashMap<u64, Value>) -> Value {
    let active: Vec<&&ArchivedMeal> = meals.iter().filter(|m| m.status.as_deref() != Some("CANCELED")).collect();
    let sum = |field: &str| {
        active
            .iter()
            .filter_map(|m| products.get(&m.product_id?)?[field].as_f64())
            .sum::<f64>()
    };
    json!({
        "kcal": round(sum("calorific"), 0),
        "protein_g": round(sum("protein"), 1),
        "carb_g": round(sum("carb"), 1),
        "fat_g": round(sum("fat"), 1),
        "fiber_g": round(sum("fiber"), 1),
        "sugar_g": round(sum("sugar"), 1),
        "salt_g": round(sum("salt"), 2),
        "price_pln": round(active.iter().filter_map(|m| m.price).sum::<f64>(), 2),
    })
}

/// The change deadline of a meal's delivery, if it's still open.
fn change_deadline(meal: &ArchivedMeal) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    meal.delivery["products_change_to"].as_str().and_then(crate::model::parse_api_time)
}

fn day_json(date: NaiveDate, meals: &[&ArchivedMeal], products: &HashMap<u64, Value>, alternatives: bool, ctx: &Ctx) -> Value {
    let delivery = &meals[0].delivery;
    let deadline = change_deadline(meals[0]);
    let menu_from = delivery["show_menu_from"].as_str().and_then(crate::model::parse_api_time);
    let rate_from = delivery["rate_from"].as_str().and_then(crate::model::parse_api_time);
    let rate_to = delivery["rate_to"].as_str().and_then(crate::model::parse_api_time);
    let now = chrono::Utc::now().fixed_offset();
    let meal_list: Vec<Value> = meals
        .iter()
        .map(|m| {
            let mut meal = json!({
                "id": m.item_id,
                "meal": m.meal_name,
                "meal_key": m.meal_key,
                "position": m.position,
                "status": m.status,
                "chosen_by_user": m.user_selected,
                "diet_id": m.delivery_diet_id,
                "dish": m.product_id.and_then(|id| products.get(&id)).map(|p| dish_summary(p, ctx)),
                "price_pln": m.price,
                "your_rating": m.rating,
                "your_comment": m.rating_comment,
            });
            if alternatives {
                meal["alternatives"] = m
                    .alternative_ids
                    .iter()
                    .filter_map(|id| products.get(id))
                    .map(|p| dish_summary(p, ctx))
                    .collect();
            }
            meal
        })
        .collect();
    json!({
        "date": date.to_string(),
        "weekday": date.weekday().to_string(),
        "status": day_status(meals, date),
        "menu_published": meals.iter().any(|m| m.product_id.is_some()),
        "menu_published_at": menu_from.map(|d| d.to_rfc3339()),
        "can_change": deadline.is_some_and(|d| d > now),
        "can_change_until": deadline.map(|d| d.to_rfc3339()),
        "can_rate": rate_from.is_some_and(|d| d <= now) && rate_to.is_some_and(|d| d > now),
        "can_rate_until": rate_to.map(|d| d.to_rfc3339()),
        "totals": totals(meals, products),
        "meals": meal_list,
    })
}

fn load_days(state: &Shared, from: NaiveDate, to: NaiveDate, alternatives: bool, base: &str) -> Result<Vec<Value>, AppError> {
    let db = archive(state)?;
    let meals = db.meals_between(&from.to_string(), &to.to_string())?;
    let mut ids: Vec<u64> = meals.iter().filter_map(|m| m.product_id).collect();
    if alternatives {
        ids.extend(meals.iter().flat_map(|m| m.alternative_ids.iter().copied()));
    }
    ids.sort_unstable();
    ids.dedup();
    let products = db.products(&ids)?;
    let history = dish_history(&db)?;
    let not_interested = db.not_interested()?;
    let ctx = Ctx { base, history: &history, not_interested: &not_interested };
    let mut by_date: BTreeMap<String, Vec<&ArchivedMeal>> = BTreeMap::new();
    for m in &meals {
        by_date.entry(m.date.clone()).or_default().push(m);
    }
    by_date
        .iter()
        .map(|(date, meals)| Ok(day_json(parse_date(date, "date")?, meals, &products, alternatives, &ctx)))
        .collect()
}

// ---------- operations shared by the REST handlers and the MCP tools ----------

pub fn status_json(state: &Shared) -> Result<Value, AppError> {
    let account = state.account.lock().unwrap().clone();
    let login_error = state.login_error.lock().unwrap().clone();
    let archive = archive(state).ok().map(|db| db.status()).transpose()?;
    Ok(json!({
        "connected_to_ntfy": account.is_some(),
        "account": account.map(|a| json!({ "first_name": a.first_name, "user_id": a.user_id })),
        "login_error": login_error,
        "today": today().to_string(),
        "archive": archive,
        "notes": "Data comes from the local archive, synced with NTFY hourly (POST /api/sync forces a sync). \
                  NTFY itself only keeps about 3 past days; older days exist only here.",
    }))
}

pub fn days_json(state: &Shared, q: &RangeQuery, base: &str) -> Result<Value, AppError> {
    let t = today();
    let (from, to) = range(q, t - chrono::Days::new(DEFAULT_PAST_DAYS), t + chrono::Days::new(DEFAULT_FUTURE_DAYS))?;
    let days = load_days(state, from, to, q.alternatives, base)?;
    Ok(json!({ "from": from.to_string(), "to": to.to_string(), "days": days }))
}

pub fn day_json_for(state: &Shared, date: &str, base: &str) -> Result<Value, AppError> {
    let date = parse_date(date, "date")?;
    load_days(state, date, date, true, base)?.pop().ok_or_else(|| not_found(format!("no delivery on {date}")))
}

/// Every meal that can still be changed: current dish, whether the user chose it, and how many
/// options there are. The options themselves come from `day_json_for`.
pub fn open_choices_json(state: &Shared, base: &str) -> Result<Value, AppError> {
    let db = archive(state)?;
    let t = today();
    let last = db.status()?["last_day"].as_str().map(|d| parse_date(d, "last_day")).transpose()?.unwrap_or(t);
    let days = load_days(state, t, last.max(t), true, base)?;
    let open: Vec<Value> = days
        .into_iter()
        .filter(|d| d["can_change"] == true && d["menu_published"] == true)
        .map(|d| {
            let meals: Vec<Value> = d["meals"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["status"] != "CANCELED")
                .map(|m| json!({
                    "id": m["id"],
                    "meal": m["meal"],
                    "meal_key": m["meal_key"],
                    "chosen_by_user": m["chosen_by_user"],
                    "dish": { "id": m["dish"]["id"], "name": m["dish"]["name"], "kcal": m["dish"]["kcal"] },
                    "options": m["alternatives"].as_array().map_or(0, Vec::len),
                }))
                .collect();
            json!({
                "date": d["date"],
                "weekday": d["weekday"],
                "can_change_until": d["can_change_until"],
                "kcal": d["totals"]["kcal"],
                "still_default": meals.iter().filter(|m| m["chosen_by_user"] == false).count(),
                "meals": meals,
            })
        })
        .collect();
    let pending: usize = open.iter().filter_map(|d| d["still_default"].as_u64()).sum::<u64>() as usize;
    Ok(json!({ "days": open, "meals_still_default": pending }))
}

pub fn dish_json(state: &Shared, id: u64, base: &str) -> Result<Value, AppError> {
    let db = archive(state)?;
    let p = db.products(&[id])?.remove(&id).ok_or_else(|| not_found(format!("no dish {id} in the archive")))?;
    let history = dish_history(&db)?;
    let not_interested = db.not_interested()?;
    let mut dish = dish_summary(&p, &Ctx { base, history: &history, not_interested: &not_interested });
    let extra = json!({
        "kj": p["kj"],
        "saturated_fat_g": p["saturated_fat"],
        "ntfy_ratings_count": p["number_of_ratings"],
        "composition": p["composition"],
        "may_contain": p["cross_allergen_label"],
        "tags": tag_values(&p["work_name_tags"]),
        "categories": p["categories"].as_array().into_iter().flatten()
            .filter_map(|c| c["value"].as_str()).collect::<Vec<_>>(),
        "same_dish_id": p["default_configurable_product_id"],
    });
    dish.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    Ok(dish)
}

pub fn stats_json(state: &Shared, q: &RangeQuery) -> Result<Value, AppError> {
    let db = archive(state)?;
    let first = db.status()?["first_day"].as_str().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
    let t = today();
    let (from, to) = range(q, first.unwrap_or(t).min(t), t)?;
    let meals: Vec<ArchivedMeal> = db
        .meals_between(&from.to_string(), &to.to_string())?
        .into_iter()
        .filter(|m| m.status.as_deref() != Some("CANCELED") && m.product_id.is_some())
        .collect();
    let ids: Vec<u64> = meals.iter().filter_map(|m| m.product_id).collect();
    let products = db.products(&ids)?;

    let mut by_date: BTreeMap<&str, Vec<&ArchivedMeal>> = BTreeMap::new();
    let mut counts: HashMap<String, (u32, Vec<i64>)> = HashMap::new();
    for m in &meals {
        by_date.entry(&m.date).or_default().push(m);
        if let Some(p) = m.product_id.and_then(|id| products.get(&id)) {
            let entry = counts.entry(p["name"].as_str().unwrap_or_default().to_string()).or_default();
            entry.0 += 1;
            entry.1.extend(m.rating);
        }
    }
    let day_totals: Vec<Value> = by_date.values().map(|ms| totals(ms, &products)).collect();
    let n = day_totals.len().max(1) as f64;
    let avg = |field: &str, digits| round(day_totals.iter().filter_map(|t| t[field].as_f64()).sum::<f64>() / n, digits);
    let mut top: Vec<(String, (u32, Vec<i64>))> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let ratings: Vec<i64> = meals.iter().filter_map(|m| m.rating).collect();

    Ok(json!({
        "from": from.to_string(),
        "to": to.to_string(),
        "days": by_date.len(),
        "meals": meals.len(),
        "meals_chosen_by_user": meals.iter().filter(|m| m.user_selected).count(),
        "average_per_day": {
            "kcal": avg("kcal", 0), "protein_g": avg("protein_g", 1), "carb_g": avg("carb_g", 1),
            "fat_g": avg("fat_g", 1), "fiber_g": avg("fiber_g", 1), "sugar_g": avg("sugar_g", 1),
            "salt_g": avg("salt_g", 2), "price_pln": avg("price_pln", 2),
        },
        "total_price_pln": round(day_totals.iter().filter_map(|t| t["price_pln"].as_f64()).sum(), 2),
        "your_average_rating": (!ratings.is_empty())
            .then(|| round(ratings.iter().sum::<i64>() as f64 / ratings.len() as f64, 2)),
        "most_eaten": top.iter().take(TOP_DISHES).map(|(name, (count, rs))| json!({
            "name": name,
            "times": count,
            "your_avg_rating": (!rs.is_empty()).then(|| round(rs.iter().sum::<i64>() as f64 / rs.len() as f64, 1)),
        })).collect::<Vec<_>>(),
    }))
}

pub fn orders_json(state: &Shared) -> Result<Value, AppError> {
    let db = archive(state)?;
    let diets: Vec<Value> = db
        .diets()?
        .iter()
        .map(|d| json!({
            "id": d["id"], "name": d["user_diet_name"], "kcal": d["kcal"], "status": d["status"],
            "first_day": d["first_delivery_day"], "last_day": d["last_delivery_day"],
            "days": d["diet_days_count"], "delivered_days": d["realized_count"],
        }))
        .collect();
    let orders: Vec<Value> = db
        .orders()?
        .iter()
        .map(|o| json!({
            "id": o["id"], "placed_at": o["created_at"], "status": o["status"],
            "first_delivery": o["first_delivery_date"], "last_delivery": o["last_delivery_date"],
            "delivery_days": o["delivery_days_count"],
            "meals_price_pln": o["products_price"], "delivery_price_pln": o["delivery_price"],
            "discount_pln": o["discount_amount"], "total_pln": o["total_price_after_discount"],
        }))
        .collect();
    Ok(json!({ "diets": diets, "orders": orders }))
}

/// Checks that `dish_id` may be chosen for meal `meal_id` right now. Returns the meal and its delivery.
pub fn check_choice(state: &Shared, meal_id: u64, dish_id: u64) -> Result<(ArchivedMeal, u64), AppError> {
    if state.read_only {
        return Err(AppError::new(StatusCode::FORBIDDEN, "read-only mode: changes are not sent to NTFY"));
    }
    let db = archive(state)?;
    let meal = db.meal(meal_id)?.ok_or_else(|| not_found(format!("no meal {meal_id} in the archive")))?;
    let what = format!("{} on {}", meal.meal_name.as_deref().unwrap_or("this meal"), meal.date);
    match change_deadline(&meal) {
        Some(deadline) if deadline > chrono::Utc::now().fixed_offset() => {}
        Some(deadline) => {
            return Err(AppError::new(StatusCode::CONFLICT, &format!("{what} can no longer be changed (deadline was {})", deadline.to_rfc3339())));
        }
        None => return Err(AppError::new(StatusCode::CONFLICT, &format!("{what} can't be changed"))),
    }
    if meal.product_id != Some(dish_id) && !meal.alternative_ids.contains(&dish_id) {
        return Err(bad_request(format!(
            "dish {dish_id} is not an option for {what}; options are {:?}",
            meal.alternative_ids
        )));
    }
    let delivery_id = db.delivery_of(meal_id)?.ok_or_else(|| not_found(format!("no delivery for meal {meal_id}")))?;
    Ok((meal, delivery_id))
}

/// Chooses `dish_id` for meal `meal_id` in NTFY (choosing the current dish confirms it).
pub async fn choose_dish(state: &Shared, meal_id: u64, dish_id: u64, base: &str) -> Result<Value, AppError> {
    let (meal, delivery_id) = check_choice(state, meal_id, dish_id)?;
    state.client.change_item(delivery_id, meal_id, dish_id).await?;
    let db = archive(state)?;
    db.record_selection(meal_id, meal.product_id, dish_id)?;
    println!("chose dish {dish_id} for meal {meal_id} via the API");
    let dish = db.products(&[dish_id])?.remove(&dish_id);
    let history = dish_history(&db)?;
    let not_interested = db.not_interested()?;
    Ok(json!({
        "id": meal_id,
        "date": meal.date,
        "meal": meal.meal_name,
        "chosen_by_user": true,
        "previous_dish_id": meal.product_id,
        "dish": dish.map(|p| dish_summary(&p, &Ctx { base, history: &history, not_interested: &not_interested })),
    }))
}

// ---------- REST handlers ----------

pub async fn status(State(state): State<Shared>) -> Result<Json<Value>, AppError> {
    Ok(Json(status_json(&state)?))
}

pub async fn days(State(state): State<Shared>, headers: HeaderMap, Query(q): Query<RangeQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(days_json(&state, &q, &base_url(&headers, &state.hostname))?))
}

pub async fn day(State(state): State<Shared>, headers: HeaderMap, Path(date): Path<String>) -> Result<Json<Value>, AppError> {
    Ok(Json(day_json_for(&state, &date, &base_url(&headers, &state.hostname))?))
}

pub async fn choices(State(state): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, AppError> {
    Ok(Json(open_choices_json(&state, &base_url(&headers, &state.hostname))?))
}

pub async fn dish(State(state): State<Shared>, headers: HeaderMap, Path(id): Path<u64>) -> Result<Json<Value>, AppError> {
    Ok(Json(dish_json(&state, id, &base_url(&headers, &state.hostname))?))
}

pub async fn stats(State(state): State<Shared>, Query(q): Query<RangeQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(stats_json(&state, &q)?))
}

pub async fn orders(State(state): State<Shared>) -> Result<Json<Value>, AppError> {
    Ok(Json(orders_json(&state)?))
}

#[derive(Deserialize)]
pub struct ChooseRequest {
    dish_id: u64,
}

pub async fn choose(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Json(req): Json<ChooseRequest>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(choose_dish(&state, id, req.dish_id, &base_url(&headers, &state.hostname)).await?))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn spec_is_valid_json_and_documents_every_route() {
        let spec: Value = serde_json::from_str(OPENAPI).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        let paths: Vec<&str> = spec["paths"].as_object().unwrap().keys().map(String::as_str).collect();
        let main = include_str!("main.rs");
        for path in &paths {
            assert!(main.contains(&format!("\"{path}\"")), "{path} is documented but not routed");
        }
        for routed in main.lines().filter_map(|l| l.trim().strip_prefix(".route(\"/api/v1")) {
            let path = format!("/api/v1{}", routed.split('"').next().unwrap());
            assert!(paths.contains(&path.as_str()), "{path} is routed but not documented");
        }
    }

    pub(crate) fn state_with_archive() -> Shared {
        let db = crate::db::Db::memory().unwrap();
        let product = |id: u64, name: &str, kcal: f64| json!({
            "id": id, "name": name, "calorific": kcal, "protein": 10.0, "carb": 20.0, "fat": 5.0,
            "allergens": [{"tag_value": {"value": "Mleko"}}], "images": [{"id": format!("{id}.jpg"), "type": "MAIN"}],
            "default_configurable_product_id": id * 10,
        });
        db.store_deliveries(&json!({
            "results": [
                {"id": 1, "date": "2020-01-02", "status": "REALIZED", "products_change_to": "2019-12-31 16:00:00",
                 "rate_from": "2020-01-02 00:00:00", "rate_to": "2999-01-01 00:00:00"},
                {"id": 2, "date": "2999-01-05", "status": "TO-BE-REALIZED", "products_change_to": "2999-01-03 16:00:00"}
            ],
            "includes": {
                "delivery_items": [
                    {"id": 10, "delivery_id": 1, "simple_product_id": 100, "diet_variant_meal_id": 500, "status": "REALIZED",
                     "is_simple_product_selected_by_user": true, "price_after_discount": 18.5, "rating_value": 5},
                    {"id": 11, "delivery_id": 1, "simple_product_id": 101, "diet_variant_meal_id": 501, "status": "CANCELED"},
                    {"id": 20, "delivery_id": 2, "simple_product_id": 101, "diet_variant_meal_id": 500, "status": "TO-BE-REALIZED"}
                ],
                "alternative_meals": [{"delivery_item_id": 20, "simple_product_ids": [101, 100]}],
                "simple_products": [product(100, "Owsianka", 350.0), product(101, "Omlet", 400.0)],
                "diet_variant_meals": [{"id": 500, "diet_variant_meal_type_id": 1}, {"id": 501, "diet_variant_meal_type_id": 3}],
                "diet_variant_meal_types": [
                    {"id": 1, "position": 1, "meal_name": {"key": "BREAKFAST", "value": "Śniadanie"}},
                    {"id": 3, "position": 3, "meal_name": {"key": "LUNCH", "value": "Obiad"}}
                ]
            }
        })).unwrap();
        Arc::new(crate::AppState {
            client: crate::orion::Client::offline(),
            hostname: crate::DEFAULT_HOSTNAME.to_string(),
            read_only: false,
            db: std::sync::Mutex::new(Some(Arc::new(db))),
            account: std::sync::Mutex::new(None),
            login_error: std::sync::Mutex::new(None),
            images: crate::images::ImageCache::new(std::env::temp_dir().join("ntfy-dashboard-test-images")).unwrap(),
        })
    }

    #[test]
    fn days_have_status_totals_and_alternatives() {
        let state = state_with_archive();
        let from = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2999, 12, 31).unwrap();
        let days = load_days(&state, from, to, true, "http://ntfy.test").unwrap();
        assert_eq!(days.len(), 2);

        let past = &days[0];
        assert_eq!(past["date"], "2020-01-02");
        assert_eq!(past["status"], "delivered");
        assert_eq!(past["can_change"], false);
        assert_eq!(past["can_rate"], true);
        assert_eq!(past["meals"][0]["id"], 10);
        // The cancelled lunch doesn't count.
        assert_eq!(past["totals"]["kcal"], 350.0);
        assert_eq!(past["totals"]["price_pln"], 18.5);
        let breakfast = &past["meals"][0];
        assert_eq!(breakfast["meal"], "Śniadanie");
        assert_eq!(breakfast["dish"]["name"], "Owsianka");
        assert_eq!(breakfast["dish"]["allergens"][0], "Mleko");
        assert_eq!(breakfast["dish"]["image_url"], "http://ntfy.test/img/100.jpg?r=LARGE");
        assert_eq!(breakfast["your_rating"], 5);

        let future = &days[1];
        assert_eq!(future["status"], "planned");
        assert_eq!(future["can_change"], true);
        assert_eq!(future["can_rate"], false);
        assert_eq!(future["can_change_until"], "2999-01-03T16:00:00+01:00");
        let names: Vec<&str> = future["meals"][0]["alternatives"].as_array().unwrap()
            .iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Omlet", "Owsianka"]);

        let without = load_days(&state, from, to, false, "http://ntfy.test").unwrap();
        assert!(without[1]["meals"][0].get("alternatives").is_none());
    }

    #[test]
    fn dishes_carry_the_not_interested_mark() {
        let state = state_with_archive();
        archive(&state).unwrap().set_not_interested(1010, true).unwrap(); // Omlet, by configurable id
        let day = day_json_for(&state, "2999-01-05", "http://ntfy.test").unwrap();
        let marks: Vec<_> = day["meals"][0]["alternatives"].as_array().unwrap().iter()
            .map(|d| (d["name"].as_str().unwrap(), d["not_interested"].as_bool().unwrap())).collect();
        assert!(marks.contains(&("Omlet", true)) && marks.contains(&("Owsianka", false)), "{marks:?}");
        assert_eq!(dish_json(&state, 101, "http://ntfy.test").unwrap()["not_interested"], true);
    }

    #[test]
    fn dishes_carry_the_users_history() {
        let state = state_with_archive();
        let day = day_json_for(&state, "2999-01-05", "http://ntfy.test").unwrap();
        let alternatives = day["meals"][0]["alternatives"].as_array().unwrap();
        let owsianka = alternatives.iter().find(|d| d["name"] == "Owsianka").unwrap();
        // Eaten (and rated 5) on 2020-01-02; the cancelled Omlet doesn't count.
        assert_eq!((owsianka["times_eaten"].as_u64(), owsianka["last_eaten"].as_str()), (Some(1), Some("2020-01-02")));
        assert_eq!(owsianka["your_avg_rating"], 5.0);
        let omlet = alternatives.iter().find(|d| d["name"] == "Omlet").unwrap();
        assert_eq!((omlet["times_eaten"].as_u64(), &omlet["last_eaten"]), (Some(0), &Value::Null));
    }

    #[test]
    fn open_choices_list_changeable_meals_only() {
        let choices = open_choices_json(&state_with_archive(), "http://ntfy.test").unwrap();
        let days = choices["days"].as_array().unwrap();
        assert_eq!(days.len(), 1, "the past day is locked");
        assert_eq!(days[0]["date"], "2999-01-05");
        let meal = &days[0]["meals"][0];
        assert_eq!((meal["id"].as_u64(), meal["dish"]["name"].as_str(), meal["options"].as_u64()), (Some(20), Some("Omlet"), Some(2)));
        assert_eq!(choices["meals_still_default"], 1);
    }

    #[test]
    fn choices_are_checked_before_anything_is_sent() {
        let state = state_with_archive();
        let status = |r: Result<(ArchivedMeal, u64), AppError>| r.map(|_| StatusCode::OK).unwrap_or_else(|e| e.status);
        assert_eq!(status(check_choice(&state, 99, 100)), StatusCode::NOT_FOUND);
        assert_eq!(status(check_choice(&state, 10, 100)), StatusCode::CONFLICT, "2020 is past its deadline");
        assert_eq!(status(check_choice(&state, 20, 555)), StatusCode::BAD_REQUEST, "not an option");
        let (meal, delivery) = check_choice(&state, 20, 100).unwrap();
        assert_eq!((meal.item_id, delivery), (20, 2));
        assert!(check_choice(&state, 20, 101).is_ok(), "the current dish can be confirmed");

        let mut read_only = Arc::try_unwrap(state_with_archive()).ok().unwrap();
        read_only.read_only = true;
        assert_eq!(status(check_choice(&Arc::new(read_only), 20, 100)), StatusCode::FORBIDDEN);
    }

    #[test]
    fn ranges_are_validated() {
        let q = |from: &str, to: &str| RangeQuery { from: Some(from.into()), to: Some(to.into()), alternatives: false };
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert!(range(&q("2026-01-02", "2026-01-01"), d, d).is_err());
        assert!(range(&q("2026-01-01", "2028-01-01"), d, d).is_err());
        assert!(range(&q("2026-13-01", "2026-01-01"), d, d).is_err());
        assert!(range(&q("2026-01-01", "2026-03-01"), d, d).is_ok());
    }
}

#[cfg(test)]
mod real_archive {
    //! `NTFY_TEST_DB=/path/to/ntfy.db cargo test real_archive -- --ignored`: runs the endpoints
    //! over a real archive and writes the responses to $NTFY_TEST_OUT for schema checks.
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    #[ignore]
    async fn dump_responses() {
        let path = std::env::var("NTFY_TEST_DB").unwrap();
        let out = std::path::PathBuf::from(std::env::var("NTFY_TEST_OUT").unwrap());
        std::fs::create_dir_all(&out).unwrap();
        let state: Shared = Arc::new(crate::AppState {
            client: crate::orion::Client::offline(),
            hostname: crate::DEFAULT_HOSTNAME.to_string(),
            read_only: false,
            db: std::sync::Mutex::new(Some(Arc::new(crate::db::Db::open(&path).unwrap()))),
            account: std::sync::Mutex::new(None),
            login_error: std::sync::Mutex::new(None),
            images: crate::images::ImageCache::new(std::env::temp_dir().join("ntfy-dashboard-test-images")).unwrap(),
        });
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, crate::DEFAULT_HOSTNAME.parse().unwrap());
        let all = || RangeQuery { from: Some("2026-01-01".into()), to: Some("2026-12-31".into()), alternatives: true };
        let write = |name: &str, v: &Value| std::fs::write(out.join(name), serde_json::to_string_pretty(v).unwrap()).unwrap();

        write("status.json", &status(State(state.clone())).await.unwrap().0);
        let days_all = days(State(state.clone()), headers.clone(), Query(all())).await.unwrap().0;
        write("days.json", &days_all);
        let date = days_all["days"][0]["date"].as_str().unwrap().to_string();
        write("day.json", &day(State(state.clone()), headers.clone(), Path(date)).await.unwrap().0);
        let dish_id = days_all["days"][0]["meals"][0]["dish"]["id"].as_u64().unwrap();
        write("dish.json", &dish(State(state.clone()), headers.clone(), Path(dish_id)).await.unwrap().0);
        write("stats.json", &stats(State(state.clone()), Query(all())).await.unwrap().0);
        write("orders.json", &orders(State(state.clone())).await.unwrap().0);
    }
}
