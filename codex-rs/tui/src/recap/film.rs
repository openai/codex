//! Build the captions and the musical timeline together, omitting empty highlights.
use super::history::Stats;
use crate::status::format_tokens_compact;
use std::cmp::Reverse;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scene {
    Opening,
    Rays,
    Bells,
    Model,
    Colony,
    Curl,
    Farewell,
}

pub(super) struct Card {
    pub scene: Scene,
    pub title: &'static str,
    pub lines: Vec<String>,
    pub start: f64,
    pub seconds: f64,
}

#[derive(Default)]
pub(super) struct Film {
    pub cards: Vec<Card>,
    pub seconds: f64,
    pub cues: [f64; 5],
}

fn quantity(count: usize, unit: &str) -> String {
    let mut value = count.to_string();
    let mut offset = value.len();
    while offset > 3 {
        offset -= 3;
        value.insert(offset, ',');
    }
    let suffix = if count == 1 { "" } else { "s" };
    format!("{value} {unit}{suffix}")
}

fn goal_time(seconds: i64) -> String {
    let minutes = (seconds / 60) as usize;
    let hours = minutes / 60;
    let (a, b) = if hours >= 24 {
        (quantity(hours / 24, "day"), (hours % 24, "hour"))
    } else if hours > 0 {
        (quantity(hours, "hour"), (minutes % 60, "minute"))
    } else if minutes > 0 {
        return quantity(minutes, "minute");
    } else {
        return "under a minute".to_string();
    };
    if b.0 == 0 {
        a
    } else {
        format!("{a} and {}", quantity(b.0, b.1))
    }
}

impl Film {
    fn add(&mut self, scene: Scene, seconds: f64, title: &'static str, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        // Skipping a highlight can put two colonies or the two jellyfish shots together.
        let scene = match (self.cards.last().map(|card| card.scene), scene) {
            (Some(Scene::Colony), Scene::Colony) | (Some(Scene::Model), Scene::Bells) => {
                Scene::Rays
            }
            _ => scene,
        };
        self.cards.push(Card {
            scene,
            title,
            lines,
            start: self.seconds,
            seconds,
        });
        self.seconds += seconds;
    }

    pub fn new(stats: Stats) -> Self {
        let mut film = Self::default();
        film.add(
            Scene::Curl,
            /*seconds*/ 7.,
            "Your year",
            vec![
                quantity(stats.prompts, "prompt"),
                quantity(stats.conversations, "conversation"),
                quantity(stats.days.len(), "active day"),
            ],
        );
        let mut rhythm = vec![];
        let streak = stats.streak();
        if streak > 1 {
            rhythm.push(format!("{} in a row", quantity(streak, "day")));
        }
        let days = [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ];
        if let Some(&max) = stats.weekdays.iter().max()
            && stats.weekdays.iter().filter(|&&n| n == max).count() == 1
            && let Some(i) = stats.weekdays.iter().position(|&n| n == max)
        {
            rhythm.push(format!("Busiest on {}s", days[i]));
        }
        film.add(Scene::Colony, /*seconds*/ 6., "Your rhythm", rhythm);
        film.cues[1] = film.seconds;
        // Prefer the earliest use when prompt counts tie, then the model ID.
        let mut models: Vec<_> = stats
            .models
            .into_iter()
            .filter(|(model, _)| model.chars().any(|c| c.is_ascii_graphic()))
            .map(|(model, (first, count))| (Reverse(count), first, model))
            .collect();
        models.sort_unstable();
        let mut highlights = Vec::new();
        for (Reverse(count), _, model) in models.into_iter().take(2) {
            if !highlights.is_empty() {
                highlights.push("Runner-up".to_string());
            }
            // Custom model IDs come from disk and are written as terminal text.
            highlights.push(
                model
                    .chars()
                    .filter(char::is_ascii_graphic)
                    .take(60)
                    .collect(),
            );
            highlights.push(quantity(count, "prompt"));
        }
        film.add(
            Scene::Model,
            /*seconds*/ 6.,
            "Your favorite model",
            highlights,
        );
        let mut work = vec![];
        if stats.tokens > 0 {
            let unit = if stats.tokens == 1 { "token" } else { "tokens" };
            let value = format_tokens_compact(stats.tokens)
                .replace('M', " million")
                .replace('B', " billion")
                .replace('T', " trillion");
            work.push(format!("{value} {unit}"));
        }
        if stats.tools > 0 {
            work.push(quantity(stats.tools, "tool call"));
        }
        if stats.agents > 0 {
            work.push(quantity(stats.agents, "subagent"));
        }
        film.add(Scene::Rays, /*seconds*/ 8., "Your work", work);
        film.cues[2] = film.seconds;
        if stats.images > 0 {
            film.add(
                Scene::Bells,
                /*seconds*/ 6.,
                "Your creativity",
                vec![format!("{} generated", quantity(stats.images, "image"))],
            );
        }
        let mut persistence = vec![];
        let (days, prompts) = stats.longest_thread;
        if days > 1 {
            persistence.push(format!(
                "One conversation spanned {} and {}",
                quantity(days, "active day"),
                quantity(prompts, "prompt")
            ));
        }
        if stats.goals > 0 {
            persistence.push(format!("{} completed", quantity(stats.goals, "goal")));
        }
        if stats.longest_goal > 0 {
            persistence.push(format!(
                "Longest completed goal: {}",
                goal_time(stats.longest_goal)
            ));
        }
        film.add(
            Scene::Colony,
            /*seconds*/ 9.,
            "Your persistence",
            persistence,
        );
        film.cues[3] = film.seconds;
        film.add(
            Scene::Farewell,
            /*seconds*/ 6.,
            "Thanks for building with me.",
            vec!["Here’s to what you make next.".into()],
        );
        film.cues[4] = film.seconds;
        // Missing chapters can collapse adjacent anchors. Keep the music continuous.
        if !film.cues.windows(2).all(|p| p[0] < p[1]) {
            film.cues = [0., 0.315, 0.6075, 0.8175, 1.].map(|t| t * film.seconds);
        }
        film
    }
}
