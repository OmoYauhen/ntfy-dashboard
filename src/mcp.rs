//! MCP server (Model Context Protocol, Streamable HTTP transport) at `/mcp`, so an assistant can
//! look at past and upcoming meals and choose dishes. Stateless: every request is a single
//! JSON-RPC message in a POST, answered with plain JSON (no SSE stream, no sessions). The tools call
//! the same functions as the REST API in `agent_api.rs`. `/mcp?detail=brief` answers in short text
//! for small models (see `brief`).

mod brief;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::agent_api::{self, RangeQuery};
use crate::{AppError, Shared};

/// Protocol revisions this server speaks, newest first. A client asking for one of these gets it;
/// otherwise it gets the newest and decides itself whether to continue.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

const INSTRUCTIONS: &str = "\
The user's meals from the Nice To Fit You (NTFY, ntfy.pl) catering: every delivered and planned meal, \
the dish options for upcoming meals, nutrition, ingredients, allergens, prices, their ratings and how \
often they had each dish. Dates are Europe/Warsaw (YYYY-MM-DD); weights in grams, energy in kcal, \
prices in PLN. Dish and meal names are Polish (Śniadanie = breakfast, Obiad = lunch, Kolacja = \
dinner, Podwieczorek = afternoon snack, Przekąska = snack).

To help choose: call get_open_choices to see which meals can still be changed (and until when), \
then get_day for a date to see every option with nutrition, allergens, NTFY customers' rating and \
times_eaten / your_avg_rating (the user's own history with the dish) and not_interested (the user \
marked the dish as one they don't want: don't suggest or choose it unless asked); get_day can narrow to one meal \
and sort the options by a nutrient (sort_by), best first. get_stats shows their usual \
intake and favourites. Meals marked chosen_by_user: false still hold the caterer's default.

choose_dish changes the user's real order. Unless they asked for that exact change, propose the \
choices and get their confirmation before calling it.";

/// Added in brief mode, where results are text.
const BRIEF_INSTRUCTIONS: &str = "\n\n\
Results are short text. To compare dishes, call get_day with date, meal and sort_by (for example \
sort_by \"protein\" for the most protein); the first option is then the best. Use the meal_id and \
dish_id numbers exactly as written.";

/// `?detail=brief` for short text results; the default is full JSON.
#[derive(serde::Deserialize)]
pub struct Detail {
    detail: Option<String>,
}

pub async fn get() -> Response {
    // No server-to-client stream: everything is answered in the POST response.
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

/// A browser on another site must not be able to drive this unauthenticated endpoint (DNS
/// rebinding): requests with an Origin must come from this host or the configured host name.
/// Agents send no Origin.
fn origin_allowed(headers: &HeaderMap, hostname: &str) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let origin_host = origin.split("://").nth(1).unwrap_or(origin).trim_end_matches('/');
    origin_host.eq_ignore_ascii_case(hostname) || (!host.is_empty() && origin_host.eq_ignore_ascii_case(host))
}

pub async fn post(State(state): State<Shared>, Query(q): Query<Detail>, headers: HeaderMap, body: String) -> Response {
    if !origin_allowed(&headers, &state.hostname) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let brief = match q.detail.as_deref() {
        None | Some("full") => false,
        Some("brief") => true,
        Some(other) => return (StatusCode::BAD_REQUEST, format!("detail must be brief or full, not {other:?}")).into_response(),
    };
    let message: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => return Json(error(Value::Null, -32700, &format!("parse error: {e}"))).into_response(),
    };
    match handle(&state, &message, &agent_api::base_url(&headers, &state.hostname), brief).await {
        Some(reply) => Json(reply).into_response(),
        // Notifications and responses get no reply.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Handles one JSON-RPC message; `None` for notifications. `brief` answers tools in short text.
pub async fn handle(state: &Shared, message: &Value, base: &str, brief: bool) -> Option<Value> {
    if message.is_array() {
        return Some(error(Value::Null, -32600, "batches are not supported"));
    }
    let id = message.get("id").cloned()?;
    let Some(method) = message["method"].as_str() else {
        return Some(error(id, -32600, "missing method"));
    };
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "ntfy-dashboard", "title": "NTFY meals", "version": env!("CARGO_PKG_VERSION") },
                "instructions": if brief { format!("{INSTRUCTIONS}{BRIEF_INSTRUCTIONS}") } else { INSTRUCTIONS.to_string() },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            if !tools().iter().any(|t| t["name"] == name) {
                return Some(error(id, -32602, &format!("unknown tool {name:?}")));
            }
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let result = call(state, name, &args, base).await.map(without_images);
            if brief { tool_text(name, result.map(|v| brief::render(name, &v))) } else { tool_result(result) }
        }
        other => return Some(error(id, -32601, &format!("method not found: {other}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Tool output as both text (for any client) and structured content; failures are reported to the
/// model as tool errors, not protocol errors, so it can react to them.
fn tool_result(result: Result<Value, AppError>) -> Value {
    match result {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": value,
            "isError": false,
        }),
        Err(e) => json!({
            "content": [{ "type": "text", "text": format!("{:#}", e.error) }],
            "isError": true,
        }),
    }
}

/// Brief mode: the result as text only. Small models tend to report success whatever happened,
/// so a failed change says plainly that nothing changed.
fn tool_text(tool: &str, result: Result<String, AppError>) -> Value {
    let (text, failed) = match result {
        Ok(text) => (text, false),
        Err(e) if tool == "choose_dish" => (format!("Error, nothing was changed: {:#}", e.error), true),
        Err(e) => (format!("Error: {:#}", e.error), true),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
}

/// Image URLs are of no use to a language model and are a large part of each dish; leave them out.
fn without_images(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("image_url");
            for v in map.values_mut() {
                *v = without_images(std::mem::take(v));
            }
        }
        Value::Array(items) => {
            for v in items.iter_mut() {
                *v = without_images(std::mem::take(v));
            }
        }
        _ => {}
    }
    value
}

fn arg_str(args: &Value, name: &str) -> Option<String> {
    args.get(name).and_then(Value::as_str).map(str::to_string)
}

fn arg_id(args: &Value, name: &str) -> Result<u64, AppError> {
    args.get(name)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .ok_or_else(|| AppError::new(StatusCode::BAD_REQUEST, &format!("{name} (an integer id) is required")))
}

async fn call(state: &Shared, name: &str, args: &Value, base: &str) -> Result<Value, AppError> {
    let range = || RangeQuery { from: arg_str(args, "from"), to: arg_str(args, "to"), alternatives: false };
    match name {
        "get_status" => agent_api::status_json(state),
        "get_open_choices" => agent_api::open_choices_json(state, base),
        "get_day" => {
            let date = arg_str(args, "date")
                .ok_or_else(|| AppError::new(StatusCode::BAD_REQUEST, "date (YYYY-MM-DD) is required"))?;
            let mut day = agent_api::day_json_for(state, &date, base)?;
            if let Some(meal) = arg_str(args, "meal") {
                only_meal(&mut day, &meal)?;
            }
            if let Some(by) = arg_str(args, "sort_by") {
                sort_options(&mut day, &by, args["ascending"] == true)?;
            }
            Ok(day)
        }
        "get_meals" => agent_api::days_json(state, &range(), base),
        "get_dish" => agent_api::dish_json(state, arg_id(args, "dish_id")?, base),
        "get_stats" => agent_api::stats_json(state, &range()),
        "get_orders" => agent_api::orders_json(state),
        "choose_dish" => agent_api::choose_dish(state, arg_id(args, "meal_id")?, arg_id(args, "dish_id")?, base).await,
        _ => unreachable!("checked against tools()"),
    }
}

/// Keeps only one meal of a day, named by its key, English or Polish name ("lunch", "Obiad", "LUNCH").
fn only_meal(day: &mut Value, wanted: &str) -> Result<(), AppError> {
    let wanted = wanted.trim().to_lowercase();
    let matches = |m: &Value| {
        let key = m["meal_key"].as_str().unwrap_or_default();
        let polish = m["meal"].as_str().unwrap_or_default().to_lowercase();
        [key.to_lowercase(), brief::english(key).to_string(), polish.clone(), ascii_polish(&polish)].contains(&wanted)
            || (key == "TEA" && wanted == "tea")
    };
    let meals = day["meals"].as_array_mut().expect("days have meals");
    let names: Vec<String> = meals
        .iter()
        .map(|m| format!("{} ({})", m["meal"].as_str().unwrap_or_default(), brief::english(m["meal_key"].as_str().unwrap_or_default())))
        .collect();
    meals.retain(|m| matches(m));
    if meals.is_empty() {
        return Err(AppError::new(StatusCode::NOT_FOUND, &format!("no meal {wanted:?} on {}; meals are {}", day["date"], names.join(", "))));
    }
    Ok(())
}

fn ascii_polish(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'ą' => 'a', 'ć' => 'c', 'ę' => 'e', 'ł' => 'l', 'ń' => 'n', 'ó' => 'o', 'ś' => 's', 'ź' | 'ż' => 'z',
            c => c,
        })
        .collect()
}

/// `sort_by` values and the dish field each sorts on.
const SORT_FIELDS: &[(&str, &str)] = &[
    ("protein", "protein_g"), ("kcal", "kcal"), ("carbs", "carb_g"), ("fat", "fat_g"), ("fiber", "fiber_g"),
    ("sugar", "sugar_g"), ("salt", "salt_g"), ("rating", "ntfy_rating"), ("times_eaten", "times_eaten"),
];

/// Sorts every meal's options by a dish field, highest first unless `ascending`; dishes without
/// the value go last. Records the order in `options_sorted_by` / `options_order`.
fn sort_options(day: &mut Value, by: &str, ascending: bool) -> Result<(), AppError> {
    let by = by.trim().to_lowercase();
    let Some((name, field)) = SORT_FIELDS.iter().find(|(name, field)| **name == by || **field == by) else {
        let names: Vec<&str> = SORT_FIELDS.iter().map(|(n, _)| *n).collect();
        return Err(AppError::new(StatusCode::BAD_REQUEST, &format!("sort_by must be one of {}", names.join(", "))));
    };
    for meal in day["meals"].as_array_mut().into_iter().flatten() {
        if let Some(options) = meal["alternatives"].as_array_mut() {
            options.sort_by(|a, b| {
                let (a, b) = (a[*field].as_f64(), b[*field].as_f64());
                match (a, b) {
                    (Some(a), Some(b)) if ascending => a.total_cmp(&b),
                    (Some(a), Some(b)) => b.total_cmp(&a),
                    (a, b) => b.is_some().cmp(&a.is_some()),
                }
            });
        }
    }
    day["options_sorted_by"] = json!(field);
    day["options_order"] = json!(format!("by {}, {} first", name.replace('_', " "), if ascending { "lowest" } else { "highest" }));
    Ok(())
}

fn read_only() -> Value {
    json!({ "readOnlyHint": true, "openWorldHint": false })
}

fn tools() -> Vec<Value> {
    let date = json!({ "type": "string", "format": "date", "description": "YYYY-MM-DD" });
    let id = |d: &str| json!({ "type": "integer", "description": d });
    vec![
        json!({
            "name": "get_status",
            "title": "Status",
            "description": "Today's date, whether the dashboard is connected to NTFY, the date range of the meal archive and when it last synced (hourly).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_open_choices",
            "title": "Meals that can still be changed",
            "description": "Every upcoming meal whose dish can still be changed, per day: deadline (can_change_until), the current dish, whether the user chose it (chosen_by_user: false means the caterer's default) and how many options there are. Use get_day for the options themselves.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_day",
            "title": "One day with all dish options",
            "description": "One delivery day: each meal's current dish and all dishes it can be changed to (alternatives), with nutrition, allergens, weight, NTFY customers' rating and the user's history (times_eaten, last_eaten, your_avg_rating) and not_interested mark; plus daily totals, change and rating deadlines. Works for past days too (what was eaten). Optionally only one meal, and options sorted by a nutrient.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": date,
                    "meal": {
                        "type": "string",
                        "enum": ["breakfast", "lunch", "dinner", "afternoon snack", "snack"],
                        "description": "Only this meal (Polish: Śniadanie, Obiad, Kolacja, Podwieczorek, Przekąska; those are accepted too).",
                    },
                    "sort_by": {
                        "type": "string",
                        "enum": SORT_FIELDS.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                        "description": "Sort each meal's options by this, highest first (rating = NTFY customers' rating).",
                    },
                    "ascending": { "type": "boolean", "description": "With sort_by: lowest first (for example the lightest dish by kcal)." },
                },
                "required": ["date"],
            },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_meals",
            "title": "Meals in a date range",
            "description": "Past and upcoming delivery days in a range (default: 7 days back to 14 ahead), each with its meals, dishes, nutrition, prices, the user's ratings and daily totals. Without the dish options; use get_day for those.",
            "inputSchema": { "type": "object", "properties": { "from": date, "to": date } },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_dish",
            "title": "Dish details",
            "description": "Everything about one dish: full ingredient list (Polish, allergens in capitals), allergens and may-contain warning, all nutrients, weight, tags, NTFY rating and the user's history with it.",
            "inputSchema": { "type": "object", "properties": { "dish_id": id("Dish id from get_day or get_meals.") }, "required": ["dish_id"] },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_stats",
            "title": "Diet statistics",
            "description": "Daily averages (kcal, protein, carbs, fat, fiber, sugar, salt, price), totals, how many meals the user chose themselves, their average rating and the most-eaten dishes over a range (default: everything archived up to today).",
            "inputSchema": { "type": "object", "properties": { "from": date, "to": date } },
            "annotations": read_only(),
        }),
        json!({
            "name": "get_orders",
            "title": "Diets and orders",
            "description": "Diet subscriptions (name, daily kcal target, delivery period) and all orders with prices.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only(),
        }),
        json!({
            "name": "choose_dish",
            "title": "Choose a dish",
            "description": "Changes the dish of one upcoming meal in the user's real NTFY order. meal_id is a meal's id from get_day / get_open_choices; dish_id must be one of that meal's alternatives (choosing the current dish confirms it as their choice). Only possible before the day's can_change_until. Confirm with the user first unless they asked for this exact change.",
            "inputSchema": {
                "type": "object",
                "properties": { "meal_id": id("The meal to change."), "dish_id": id("The dish to choose.") },
                "required": ["meal_id", "dish_id"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_api::tests::state_with_archive;

    async fn rpc(state: &Shared, method: &str, params: Value) -> Value {
        let msg = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        handle(state, &msg, "http://ntfy.test", false).await.unwrap()
    }

    #[tokio::test]
    async fn initialize_negotiates_the_protocol() {
        let state = state_with_archive();
        let r = rpc(&state, "initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } })).await;
        assert_eq!(r["id"], 7);
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        assert!(r["result"]["instructions"].as_str().unwrap().contains("choose_dish"));
        let newer = rpc(&state, "initialize", json!({ "protocolVersion": "2099-01-01" })).await;
        assert_eq!(newer["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[tokio::test]
    async fn lists_tools_with_schemas() {
        let r = rpc(&state_with_archive(), "tools/list", json!({})).await;
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["get_status", "get_open_choices", "get_day", "get_meals", "get_dish", "get_stats", "get_orders", "choose_dish"]);
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
            assert!(!t["description"].as_str().unwrap().is_empty());
        }
        let choose = tools.iter().find(|t| t["name"] == "choose_dish").unwrap();
        assert_eq!(choose["annotations"]["readOnlyHint"], false);
        assert_eq!(choose["inputSchema"]["required"], json!(["meal_id", "dish_id"]));
    }

    #[tokio::test]
    async fn tools_return_structured_results_and_tool_errors() {
        let state = state_with_archive();
        let day = rpc(&state, "tools/call", json!({ "name": "get_day", "arguments": { "date": "2999-01-05" } })).await;
        let result = &day["result"];
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"]["meals"][0]["alternatives"].as_array().unwrap().len(), 2);
        assert!(!result["content"][0]["text"].as_str().unwrap().contains("image_url"), "no image URLs for the model");
        let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"]);

        let open = rpc(&state, "tools/call", json!({ "name": "get_open_choices" })).await;
        assert_eq!(open["result"]["structuredContent"]["meals_still_default"], 1);

        // Refused choices come back as tool errors the model can read, before anything is sent.
        let bad = rpc(&state, "tools/call", json!({ "name": "choose_dish", "arguments": { "meal_id": 20, "dish_id": 555 } })).await;
        assert_eq!(bad["result"]["isError"], true);
        assert!(bad["result"]["content"][0]["text"].as_str().unwrap().contains("not an option"));
        let missing = rpc(&state, "tools/call", json!({ "name": "get_day", "arguments": {} })).await;
        assert_eq!(missing["result"]["isError"], true);

        let unknown = rpc(&state, "tools/call", json!({ "name": "order_pizza" })).await;
        assert_eq!(unknown["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn get_day_narrows_to_a_meal_and_sorts_options() {
        let state = state_with_archive();
        let day = |args: Value| {
            let state = state.clone();
            async move { rpc(&state, "tools/call", json!({ "name": "get_day", "arguments": args })).await["result"].clone() }
        };
        let names = |r: &Value| -> Vec<String> {
            r["structuredContent"]["meals"][0]["alternatives"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap().to_string()).collect()
        };
        for meal in ["breakfast", "Śniadanie", "sniadanie", "BREAKFAST"] {
            let r = day(json!({ "date": "2999-01-05", "meal": meal })).await;
            assert_eq!(r["structuredContent"]["meals"].as_array().unwrap().len(), 1, "{meal}");
        }
        let missing = day(json!({ "date": "2999-01-05", "meal": "lunch" })).await;
        assert_eq!(missing["isError"], true);
        assert!(missing["content"][0]["text"].as_str().unwrap().contains("Śniadanie (breakfast)"));

        let r = day(json!({ "date": "2999-01-05", "sort_by": "kcal" })).await;
        assert_eq!(names(&r), ["Omlet", "Owsianka"]);
        assert_eq!(r["structuredContent"]["options_order"], "by kcal, highest first");
        let r = day(json!({ "date": "2999-01-05", "sort_by": "kcal", "ascending": true })).await;
        assert_eq!(names(&r), ["Owsianka", "Omlet"]);
        assert_eq!(day(json!({ "date": "2999-01-05", "sort_by": "colour" })).await["isError"], true);
    }

    #[tokio::test]
    async fn brief_mode_answers_in_text() {
        let state = state_with_archive();
        let call = |name: &str, args: Value| {
            let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } });
            let state = state.clone();
            async move { handle(&state, &msg, "http://ntfy.test", true).await.unwrap()["result"].clone() }
        };
        let r = call("get_day", json!({ "date": "2999-01-05", "meal": "breakfast", "sort_by": "kcal", "ascending": true })).await;
        assert!(r.get("structuredContent").is_none());
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Sat 2999-01-05 (planned).\nDishes can be changed until 2999-01-03 16:00."), "{text}");
        assert!(text.contains("Śniadanie (breakfast), meal_id 20:"), "{text}");
        let options = text.split("Options, by kcal, lowest first:\n").nth(1).expect(text);
        assert_eq!(
            options,
            "- dish_id 100: Owsianka | 350 kcal, protein 10 g, carbs 20 g, fat 5 g | user had it 1× (last 2020-01-02), rated it 5\n\
             - dish_id 101 (current dish, caterer's default, not chosen by the user): Omlet | 400 kcal, protein 10 g, carbs 20 g, fat 5 g | user never had it"
        );

        let open = call("get_open_choices", json!({})).await;
        let text = open["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("1 of them still hold the caterer's default dish."), "{text}");
        assert!(text.contains("- Śniadanie (breakfast), meal_id 20: dish_id 101: Omlet (400 kcal) | caterer's default, not chosen by the user | 2 options"), "{text}");

        let past = call("get_meals", json!({ "from": "2020-01-01", "to": "2020-01-03" })).await;
        let text = past["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("- Śniadanie (breakfast), meal_id 10: dish_id 100: Owsianka (protein 10 g, 350 kcal, carbs 20 g, fat 5 g) | user's rating 5/5"), "{text}");
        assert!(text.contains("- Obiad (lunch), meal_id 11: cancelled"), "{text}");

        // Other tools: JSON without empty fields; errors stay errors.
        let status = call("get_status", json!({})).await;
        assert!(!status["content"][0]["text"].as_str().unwrap().contains("null"));
        let refused = call("choose_dish", json!({ "meal_id": 20, "dish_id": 555 })).await;
        assert_eq!(refused["isError"], true);
        assert!(refused["content"][0]["text"].as_str().unwrap().starts_with("Error, nothing was changed: dish 555 is not an option"));

        // A past day: the dish eaten and the user's rating, no options.
        let past = call("get_day", json!({ "date": "2020-01-02" })).await;
        let text = past["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Dish: dish_id 100: Owsianka | protein 10 g, 350 kcal, carbs 20 g, fat 5 g | chosen by the user.\nUser's rating: 5/5."), "{text}");
        assert!(text.contains("Meals can be rated until 2999-01-01 00:00."), "{text}");
        assert!(!text.contains("Options"), "{text}");

        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
        let r = handle(&state, &init, "", true).await.unwrap();
        assert!(r["result"]["instructions"].as_str().unwrap().contains("Results are short text"));
    }

    #[tokio::test]
    async fn detail_is_brief_or_full() {
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string();
        let status = |detail: Option<&str>| {
            let q = Detail { detail: detail.map(str::to_string) };
            let (state, ping) = (state_with_archive(), ping.clone());
            async move { post(State(state), Query(q), HeaderMap::new(), ping).await.status() }
        };
        assert_eq!(status(None).await, StatusCode::OK);
        assert_eq!(status(Some("brief")).await, StatusCode::OK);
        assert_eq!(status(Some("full")).await, StatusCode::OK);
        assert_eq!(status(Some("short")).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn protocol_edges() {
        let state = state_with_archive();
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(&state, &note, "", false).await.is_none(), "notifications get no reply");
        let batch = json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]);
        assert_eq!(handle(&state, &batch, "", false).await.unwrap()["error"]["code"], -32600);
        assert_eq!(rpc(&state, "ping", json!({})).await["result"], json!({}));
        assert_eq!(rpc(&state, "resources/list", json!({})).await["error"]["code"], -32601);
    }

    #[test]
    fn only_same_origin_browsers_are_allowed() {
        let host = crate::DEFAULT_HOSTNAME;
        let headers = |host: &str, origin: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            if let Some(o) = origin {
                h.insert(header::ORIGIN, o.parse().unwrap());
            }
            h
        };
        assert!(origin_allowed(&headers(host, None), host), "agents send no Origin");
        assert!(origin_allowed(&headers(host, Some(&format!("http://{host}"))), host));
        assert!(!origin_allowed(&headers(host, Some("http://evil.example")), host));
        assert!(!origin_allowed(&headers(host, Some(&format!("http://{host}.evil.example"))), host));
        // Reached through another name (say, an IP): the configured host name is still accepted.
        assert!(origin_allowed(&headers("100.64.0.1", Some(&format!("http://{host}"))), host));
        assert!(origin_allowed(&headers("localhost:8080", Some("http://localhost:8080")), host));
    }

    #[test]
    fn absolute_urls_fall_back_to_the_configured_host_name() {
        assert_eq!(agent_api::base_url(&HeaderMap::new(), "meals.example"), "http://meals.example");
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "localhost:8080".parse().unwrap());
        assert_eq!(agent_api::base_url(&h, "meals.example"), "http://localhost:8080");
    }
}
