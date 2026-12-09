//! Exercise compositions that would be impractical to enumerate as snapshots.
//! Keep the corpus deterministic. Turn reduced failures into named Markdown fixtures.

use super::UiTree;
use rand::Rng;
use rand::SeedableRng;
use rand::rngs::StdRng;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use serde_json::Value;
use serde_json::json;
use syntect::highlighting::Theme;

fn generate(rng: &mut StdRng, depth: usize) -> Value {
    if depth == 0 || rng.random_ratio(1, 3) {
        let words = ["A", "a b c", "界!", "e\u{301} f", "🦀", " x\ny ", "abcdef"];
        let label = words[rng.random_range(0..words.len())];
        let mut props = json!({});
        if rng.random_bool(0.5) {
            props["maxLines"] = json!(rng.random_range(1..=2));
        }
        return json!({"type":"text","props":props,"children":[label]});
    }
    let kind = if rng.random_bool(0.5) { "row" } else { "col" };
    let children: Vec<_> = (0..rng.random_range(1..=3))
        .map(|_| generate(rng, depth - 1))
        .collect();
    json!({"type":kind,"props":{"gap":rng.random_range(0..=2)},"children":children})
}

// Prefer an entire child, then try deleting siblings and simplifying descendants.
// Each candidate has strictly fewer nodes. Preserve the particular failing property.
fn smaller(tree: &Value) -> Vec<Value> {
    let Some(children) = tree["children"].as_array() else {
        return Vec::new();
    };
    let mut candidates = children.clone();
    for (index, child) in children.iter().enumerate() {
        let mut fewer = tree.clone();
        fewer["children"].as_array_mut().unwrap().remove(index);
        candidates.push(fewer);
        for simpler in smaller(child) {
            let mut nested = tree.clone();
            nested["children"][index] = simpler;
            candidates.push(nested);
        }
    }
    candidates
}

fn violation(input: &Value, area: Rect) -> Option<&'static str> {
    let parsed = input.to_string().parse::<UiTree>().unwrap();
    let theme = Theme::default();
    let render = |tree: &crate::ui_tree::PreparedUiTree, area| {
        let mut buffer = Buffer::empty(area);
        tree.render(area, &theme, &mut buffer, /*plain_style*/ None);
        buffer
    };
    let fresh = render(&parsed.clone().prepare(), area);
    let larger = Rect::new(0, 0, area.width, area.height + 4);
    let tree = parsed.clone().prepare();
    if !tree.probes_match_fresh(area.as_size()) {
        return Some("cached intrinsic height differs from a fresh probe");
    }
    let size = tree.measure(larger.as_size());
    if render(&tree, area) != fresh {
        return Some("measurement changed paint");
    }
    let tall = render(&tree, larger);
    if tall != render(&parsed.prepare(), larger) {
        return Some("intermediate resize changed paint");
    }
    if render(&tree, area) != fresh {
        return Some("resize changed paint");
    }
    if size.height <= area.height && tall.content[..fresh.content.len()] != fresh.content {
        return Some("complete layout changed with extra height");
    }
    let (actual, expected) = super::translated_buffers(&fresh, |viewport, buffer| {
        tree.render(viewport, &theme, buffer, /*plain_style*/ None);
    });
    (actual != expected).then_some("translation changed paint or escaped the viewport")
}

#[test]
fn generated_layouts_preserve_cells() {
    let mut rng = StdRng::seed_from_u64(0x51_7e);
    for _ in 0..96 {
        let input = generate(&mut rng, /*depth*/ 3);
        for width in [1, 2, 5, 9] {
            for height in [1, 3, 7] {
                let area = Rect::new(0, 0, width, height);
                if let Some(reason) = violation(&input, area) {
                    let mut example = input.clone();
                    while let Some(next) = smaller(&example)
                        .into_iter()
                        .find(|tree| violation(tree, area) == Some(reason))
                    {
                        example = next;
                    }
                    panic!("{reason} at {width}x{height}\n{example:#}");
                }
            }
        }
    }
}
