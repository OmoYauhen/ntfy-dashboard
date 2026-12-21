//! Brief mode (`/mcp?detail=brief`): tool results as short plain text instead of JSON, for small
//! local models that lose track in kilobytes of JSON. Day listings keep what a choice needs (ids,
//! names, main nutrients, ratings, the user's history); everything else is left to `get_dish`.
//! Tools without a text form get their JSON with empty fields dropped.

use serde_json::Value;

/// The tool's result as the text the model reads.
pub fn render(tool: &str, v: &Value) -> String {
    match tool {
        "get_day" => day(v),
        "get_open_choices" => open_choices(v),
        "get_meals" => meals(v),
        "choose_dish" => chosen(v),
        _ => compact(v.clone()).to_string(),
    }
}

/// English name of a meal key; meal names in the data are Polish.
pub fn english(meal_key: &str) -> &'static str {
    match meal_key {
        "BREAKFAST" => "breakfast",
        "LUNCH" => "lunch",
        "TEA" => "afternoon snack",
        "DINNER" => "dinner",
        "SNACK" => "snack",
        _ => "meal",
    }
}

/// A number without a useless ".0".
fn num(v: &Value) -> String {
    match v.as_f64() {
        Some(f) if f.fract() == 0.0 => format!("{f:.0}"),
        Some(f) => f.to_string(),
        None => "?".into(),
    }
}

/// "2026-12-05T16:00:00+01:00" → "2026-12-05 16:00" (all times are Polish local time).
fn time(v: &Value) -> String {
    let s = v.as_str().unwrap_or_default();
    s.get(..16).map_or_else(|| s.to_string(), |t| t.replace('T', " "))
}

/// Nutrients of a dish; the one the options are sorted by comes first.
fn nutrients(d: &Value, first: Option<&str>) -> String {
    let mut fields = vec![("protein_g", "protein", " g"), ("kcal", "", " kcal"), ("carb_g", "carbs", " g"), ("fat_g", "fat", " g")];
    if let Some(pos) = first.and_then(|f| fields.iter().position(|(k, ..)| *k == f)) {
        let f = fields.remove(pos);
        fields.insert(0, f);
    } else if let Some(f) = first.filter(|f| f.ends_with("_g") && d[*f].is_number()) {
        fields.insert(0, (f, f.trim_end_matches("_g"), " g"));
    }
    fields
        .iter()
        .filter(|(k, ..)| d[*k].is_number())
        .map(|(k, label, unit)| if label.is_empty() { format!("{}{unit}", num(&d[*k])) } else { format!("{label} {}{unit}", num(&d[*k])) })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Ratings and how often the user had the dish.
fn reputation(d: &Value) -> String {
    let mut parts = vec![];
    if d["ntfy_rating"].is_number() {
        parts.push(format!("NTFY rating {}", num(&d["ntfy_rating"])));
    }
    if d["not_interested"] == true {
        parts.push("user marked it NOT INTERESTED".into());
    }
    match d["times_eaten"].as_u64() {
        Some(n) if n > 0 => {
            let mut had = format!("user had it {n}×");
            if let Some(last) = d["last_eaten"].as_str() {
                had += &format!(" (last {last})");
            }
            if d["your_avg_rating"].is_number() {
                had += &format!(", rated it {}", num(&d["your_avg_rating"]));
            }
            parts.push(had);
        }
        Some(_) => parts.push("user never had it".into()),
        None => {}
    }
    parts.join(" | ")
}

fn meal_title(m: &Value) -> String {
    let name = m["meal"].as_str().unwrap_or("Meal");
    format!("{name} ({}), meal_id {}", english(m["meal_key"].as_str().unwrap_or_default()), m["id"])
}

fn chooser(m: &Value) -> &'static str {
    if m["chosen_by_user"] == true { "chosen by the user" } else { "caterer's default, not chosen by the user" }
}

fn day(v: &Value) -> String {
    let mut out = vec![format!("{} {} ({}).", v["weekday"].as_str().unwrap_or_default(), v["date"].as_str().unwrap_or_default(), v["status"].as_str().unwrap_or_default())];
    let open = v["can_change"] == true;
    if open {
        out.push(format!("Dishes can be changed until {}.", time(&v["can_change_until"])));
    } else if v["status"] == "planned" {
        out.push("Dishes can no longer be changed.".into());
    }
    if v["can_rate"] == true {
        out.push(format!("Meals can be rated until {}.", time(&v["can_rate_until"])));
    }
    if v["menu_published"] == false {
        out.push("The menu is not published yet.".into());
    }
    out.push(format!("Day total: {}.", nutrients(&v["totals"], None)));
    let sort = v["options_sorted_by"].as_str();
    for m in v["meals"].as_array().into_iter().flatten() {
        out.push(String::new());
        if m["status"] == "CANCELED" {
            out.push(format!("{}: cancelled.", meal_title(m)));
            continue;
        }
        out.push(format!("{}:", meal_title(m)));
        let dish = &m["dish"];
        // While the meal can be changed, the current dish is only marked in the option list, so a
        // small model reading top to bottom meets the best option first.
        let options = m["alternatives"].as_array().filter(|a| open && !a.is_empty());
        match options {
            Some(options) => {
                out.push(match v["options_order"].as_str() {
                    Some(order) => format!("Options, {order}:"),
                    None => "Options:".into(),
                });
                for d in options {
                    let current = if d["id"] == dish["id"] { format!(" (current dish, {})", chooser(m)) } else { String::new() };
                    let rep = reputation(d);
                    let rep = if rep.is_empty() { rep } else { format!(" | {rep}") };
                    out.push(format!("- dish_id {}{current}: {} | {}{rep}", d["id"], d["name"].as_str().unwrap_or_default(), nutrients(d, sort)));
                }
            }
            None if dish.is_object() => {
                out.push(format!("Dish: dish_id {}: {} | {} | {}.", dish["id"], dish["name"].as_str().unwrap_or_default(), nutrients(dish, sort), chooser(m)));
            }
            None => out.push("No dish yet.".into()),
        }
        if m["your_rating"].is_number() {
            let comment = m["your_comment"].as_str().map(|c| format!(" ({c})")).unwrap_or_default();
            out.push(format!("User's rating: {}/5{comment}.", num(&m["your_rating"])));
        }
    }
    out.join("\n")
}

fn open_choices(v: &Value) -> String {
    let days = v["days"].as_array().map(Vec::as_slice).unwrap_or_default();
    if days.is_empty() {
        return "No meals can be changed right now.".into();
    }
    let mut out = vec!["Meals that can still be changed. get_day with a date (and meal) shows the options.".to_string()];
    match v["meals_still_default"].as_u64() {
        Some(0) | None => out.push("The user has chosen every one of them.".into()),
        Some(n) => out.push(format!("{n} of them still hold the caterer's default dish.")),
    }
    for d in days {
        out.push(String::new());
        out.push(format!("{} {}, can be changed until {}:", d["weekday"].as_str().unwrap_or_default(), d["date"].as_str().unwrap_or_default(), time(&d["can_change_until"])));
        for m in d["meals"].as_array().into_iter().flatten() {
            out.push(format!(
                "- {}: dish_id {}: {} ({} kcal) | {} | {} options",
                meal_title(m), m["dish"]["id"], m["dish"]["name"].as_str().unwrap_or_default(), num(&m["dish"]["kcal"]), chooser(m), m["options"]
            ));
        }
    }
    out.join("\n")
}

fn meals(v: &Value) -> String {
    let mut out = vec![format!("Delivery days from {} to {}:", v["from"].as_str().unwrap_or_default(), v["to"].as_str().unwrap_or_default())];
    for d in v["days"].as_array().into_iter().flatten() {
        out.push(String::new());
        out.push(format!("{} {} ({}): {}.", d["weekday"].as_str().unwrap_or_default(), d["date"].as_str().unwrap_or_default(), d["status"].as_str().unwrap_or_default(), nutrients(&d["totals"], None)));
        for m in d["meals"].as_array().into_iter().flatten() {
            if m["status"] == "CANCELED" {
                out.push(format!("- {}: cancelled", meal_title(m)));
                continue;
            }
            let dish = &m["dish"];
            let mut line = format!("- {}: dish_id {}: {} ({})", meal_title(m), dish["id"], dish["name"].as_str().unwrap_or("no dish yet"), nutrients(dish, None));
            if m["your_rating"].is_number() {
                line += &format!(" | user's rating {}/5", num(&m["your_rating"]));
            }
            out.push(line);
        }
    }
    out.join("\n")
}

fn chosen(v: &Value) -> String {
    format!(
        "Done: {} on {} (meal_id {}) is now dish_id {}: {}.",
        v["meal"].as_str().unwrap_or("the meal"), v["date"].as_str().unwrap_or_default(), v["id"], v["dish"]["id"], v["dish"]["name"].as_str().unwrap_or_default()
    )
}

/// The value without nulls and empty lists or objects.
fn compact(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, compact(v)))
                .filter(|(_, v)| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(|o| o.is_empty())))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(compact).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_and_times_read_naturally() {
        assert_eq!(num(&json!(1708.0)), "1708");
        assert_eq!(num(&json!(42.2)), "42.2");
        assert_eq!(time(&json!("2026-12-05T16:00:00+01:00")), "2026-12-05 16:00");
        assert_eq!(compact(json!({ "a": null, "b": [], "c": { "d": null }, "e": 1 })), json!({ "e": 1 }));
    }

    #[test]
    fn not_interested_dishes_are_called_out() {
        assert!(reputation(&json!({ "times_eaten": 0, "not_interested": true })).contains("NOT INTERESTED"));
        assert!(!reputation(&json!({ "times_eaten": 0, "not_interested": false })).contains("NOT INTERESTED"));
    }

    #[test]
    fn the_sort_nutrient_comes_first() {
        let d = json!({ "kcal": 500.0, "protein_g": 30.0, "carb_g": 40.0, "fat_g": 10.0, "fiber_g": 6.5 });
        assert_eq!(nutrients(&d, None), "protein 30 g, 500 kcal, carbs 40 g, fat 10 g");
        assert_eq!(nutrients(&d, Some("kcal")), "500 kcal, protein 30 g, carbs 40 g, fat 10 g");
        assert_eq!(nutrients(&d, Some("fiber_g")), "fiber 6.5 g, protein 30 g, 500 kcal, carbs 40 g, fat 10 g");
    }
}
