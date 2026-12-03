//! MCP server (Model Context Protocol, Streamable HTTP transport) at `/mcp`, so an assistant can
//! look at past and upcoming meals and choose dishes. Stateless: every request is a single
//! JSON-RPC message in a POST, answered with plain JSON (no SSE stream, no sessions). The tools call
//! the same functions as the REST API in `agent_api.rs`.

use axum::{
    Json,
    extract::State,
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
times_eaten / your_avg_rating (the user's own history with the dish). get_stats shows their usual \
intake and favourites. Meals marked chosen_by_user: false still hold the caterer's default.

choose_dish changes the user's real order. Unless they asked for that exact change, propose the \
choices and get their confirmation before calling it.";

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

pub async fn post(State(state): State<Shared>, headers: HeaderMap, body: String) -> Response {
    if !origin_allowed(&headers, &state.hostname) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let message: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => return Json(error(Value::Null, -32700, &format!("parse error: {e}"))).into_response(),
    };
    match handle(&state, &message, &agent_api::base_url(&headers, &state.hostname)).await {
        Some(reply) => Json(reply).into_response(),
        // Notifications and responses get no reply.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Handles one JSON-RPC message; `None` for notifications.
pub async fn handle(state: &Shared, message: &Value, base: &str) -> Option<Value> {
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
                "instructions": INSTRUCTIONS,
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
            tool_result(call(state, name, &args, base).await.map(without_images))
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
            agent_api::day_json_for(state, &date, base)
        }
        "get_meals" => agent_api::days_json(state, &range(), base),
        "get_dish" => agent_api::dish_json(state, arg_id(args, "dish_id")?, base),
        "get_stats" => agent_api::stats_json(state, &range()),
        "get_orders" => agent_api::orders_json(state),
        "choose_dish" => agent_api::choose_dish(state, arg_id(args, "meal_id")?, arg_id(args, "dish_id")?, base).await,
        _ => unreachable!("checked against tools()"),
    }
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
            "description": "One delivery day: each meal's current dish and all dishes it can be changed to (alternatives), with nutrition, allergens, weight, NTFY customers' rating and the user's history (times_eaten, last_eaten, your_avg_rating); plus daily totals, change and rating deadlines. Works for past days too (what was eaten).",
            "inputSchema": { "type": "object", "properties": { "date": date }, "required": ["date"] },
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
        handle(state, &msg, "http://ntfy.test").await.unwrap()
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
    async fn protocol_edges() {
        let state = state_with_archive();
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(&state, &note, "").await.is_none(), "notifications get no reply");
        let batch = json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]);
        assert_eq!(handle(&state, &batch, "").await.unwrap()["error"]["code"], -32600);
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
