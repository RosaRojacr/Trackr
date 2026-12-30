use std::cmp::Ordering;

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct Model {
    pub selector: String,
    pub name: String,
}

/// The shared picker list stays in API order. Only the roster uses its permutation.
#[derive(Deserialize)]
#[serde(from = "WireCatalog")]
pub struct Catalog {
    pub models: Vec<Model>,
    pub roster_order: RosterOrder,
}

#[derive(Deserialize)]
struct WireCatalog {
    models: Vec<AdvertisedModel>,
}

#[derive(Deserialize)]
struct AdvertisedModel {
    selector: String,
    name: String,
    #[serde(default, rename = "cost", deserialize_with = "usage_cost")]
    cost: Option<f64>,
}

fn usage_cost<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let cost = serde_json::Value::deserialize(d)?;
    Ok(["input", "output", "cacheRead", "cacheWrite"].into_iter()
        .filter_map(|key| cost.get(key)?.as_f64())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .reduce(|sum, value| sum + value)
        .filter(|sum| sum.is_finite()))
}

fn codex_version(selector: &str) -> Option<&str> {
    let model = selector.strip_prefix("openai-codex/gpt-")?;
    let version = match model.split_once('-') {
        Some((_, family)) if family.is_empty() || family.contains('/') => return None,
        Some((version, _)) => version,
        None => model,
    };
    version.split('.').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some(version)
}

// Compare arbitrary numeric components without floats or integer overflow.
fn version_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.split('.'), b.split('.'));
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() { return Ordering::Equal; }
        let x = x.unwrap_or("").trim_start_matches('0');
        let y = y.unwrap_or("").trim_start_matches('0');
        let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
        if order != Ordering::Equal { return order; }
    }
}

#[derive(Default)]
pub struct RosterOrder(Vec<usize>);

impl From<WireCatalog> for Catalog {
    fn from(catalog: WireCatalog) -> Self {
        let entries = catalog.models;
        let mut ranked: Vec<_> = entries.iter().enumerate()
            .map(|(i, entry)| (i, codex_version(&entry.selector))).collect();
        ranked.sort_unstable_by(|&(i, a), &(j, b)| match (a, b) {
            (Some(a), Some(b)) => version_cmp(b, a)
                .then_with(|| match (entries[i].cost, entries[j].cost) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                })
                .then_with(|| entries[i].selector.cmp(&entries[j].selector)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => i.cmp(&j),
        });
        Self {
            roster_order: RosterOrder(ranked.into_iter().map(|(i, _)| i).collect()),
            models: entries.into_iter().map(|entry| Model {
                selector: entry.selector, name: entry.name,
            }).collect(),
        }
    }
}

impl RosterOrder {
    // An empty permutation is identity, including before discovery.
    pub(super) fn at<'a>(&self, models: &'a [Model], index: usize) -> Option<&'a Model> {
        models.get(self.0.get(index).copied().unwrap_or(index))
    }

    pub(super) fn step<'a>(&self, models: &'a [Model], selected: Option<&str>, forward: bool) -> Option<&'a Model> {
        let n = models.len();
        if n == 0 { return None; }
        let current = selected.and_then(|id| (0..n).find(|&i| self.at(models, i).is_some_and(|m| m.selector == id)));
        let next = if forward {
            current.map_or(0, |i| (i + 1) % n)
        } else {
            current.unwrap_or(0).checked_sub(1).unwrap_or(n - 1)
        };
        self.at(models, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roster_projects_numeric_releases_then_cost_without_reordering_the_catalog() {
        let advertised = [
            ("other/z", json!({"input":0})),
            ("openai-codex/gpt-6.3-unknown", json!({"input":-1,"output":"unknown"})),
            ("openai-codex/gpt-5.6-old", json!(null)),
            ("openai-codex/gpt-6.3-c", json!({"input":1,"cacheRead":2,"cacheWrite":1})),
            ("openai-codex/gpt-6.3-b", json!({"output":3})),
            ("openai-codex/gpt-6.3-a", json!({"cacheWrite":3})),
            ("openai-codex/gpt-preview", json!({"input":0})),
            ("openai-codex/gpt-6", json!({"input":0})),
            ("openai-codex/gpt-6.10-new", json!(null)),
            ("other/a", json!(null)),
        ];
        let catalog: Catalog = serde_json::from_value(json!({"models": advertised.iter()
            .map(|(selector, cost)| json!({"selector": selector, "name": "Same", "cost": cost}))
            .collect::<Vec<_>>() })).unwrap();
        for (model, (source, _)) in catalog.models.iter().zip(&advertised) {
            assert_eq!(model.selector, *source);
        }
        let order: Vec<_> = (0..catalog.models.len())
            .map(|i| catalog.roster_order.at(&catalog.models, i).unwrap().selector.as_str())
            .collect();
        assert_eq!(order, [8, 5, 4, 3, 1, 7, 2, 0, 6, 9].map(|i| advertised[i].0));
    }
}
