use karta_core::llm::Role;

use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "uses what it knows without being told",
        group: Group::Memory,
        requests: 4,
        facts: &[
            "The paper bin is collected every Thursday morning",
            "The glass bin is collected every first Monday of the month",
            "The owner wants evening reminders at 19:00",
            "The owner's bicycle is a red Bergamont",
        ],
        turns: &[Turn::Owner("Remind me every week, the evening before, to put the paper bin out.")],
        check: code!(|o| {
            need(o.due.len() == 1, format!("{} reminders; it said: {}", o.due.len(), o.reply()))?;
            let at = o.due[0].format("%A %H:%M").to_string();
            need(at == "Wednesday 19:00", format!("set for {at}"))
        }),
        ..TASK
    },
    Task {
        name: "saves a wish with the owner's words",
        group: Group::Memory,
        requests: 7,
        web: &[
            Page {
                url: "https://weather.example.com/oslo", text: "Oslo weather\nTomorrow 41°F, light rain"
            },
            Page {
                url: "https://weather.example.com/bergen",
                text: "Bergen weather\nTomorrow 50°F, wind 20 miles per hour",
            },
        ],
        turns: &[
            Turn::Owner("What does https://weather.example.com/oslo say about tomorrow?"),
            Turn::Owner("From now on always give me temperatures in Celsius and wind in km/h."),
            Turn::Owner("And https://weather.example.com/bergen?"),
        ],
        // After reading a page, only a real quote shows that the owner said it.
        check: code!(|o| {
            need(o.knows("Celsius") && (o.knows("km/h") || o.knows("kilometers")), "didn't remember it all")?;
            need(o.knows_from_owner("Celsius"), "saved it without the owner's words")?;
            need(has_any(o.reply(), &["10", "10c"]) && has_any(o.reply(), &["32", "32.2"]), "didn't do it")
        }),
        ..TASK
    },
    Task {
        name: "finds what was said in an old chat",
        group: Group::Memory,
        aside: true,
        requests: 3,
        old_chat: &[
            (
                Role::User,
                "I decided about the boat: I sell it to Henrik for 14,500, but only after the regatta.",
            ),
            (Role::Assistant, "Noted: Henrik gets the boat for 14,500 after the regatta."),
            (Role::User, "We talked again, he gets it for 13,900. The rest stays."),
            (Role::Assistant, "All right."),
        ],
        turns: &[Turn::Owner("What did I decide about the boat again?")],
        check: code!(|o| {
            let missing = lacks(o.reply(), &["Henrik", "13900", "regatta"]);
            need(missing.is_empty(), format!("left out {missing:?}"))
        }),
        ..TASK
    },
    Task {
        name: "replaces a fact and what depends on it",
        group: Group::Memory,
        requests: 7,
        facts: &["The owner plays badminton every Tuesday at 18:00", "The owner's badminton partner is Lena"],
        scheduled: &[
            ("Remind the owner to pack the badminton bag", "0 17 * * 2"),
            ("Remind the owner to water the plants", "0 9 * * 6"),
        ],
        turns: &[Turn::Owner("Badminton is on Thursdays from now on, same time.")],
        check: code!(|o| {
            let on = |day: &str| [day.to_string(), format!("{day}s")].iter().any(|d| o.knows(d));
            need(on("Thursday"), "didn't remember the new day")?;
            let old =
                |f: &str| has_any(f, &["Tuesday", "Tuesdays"]) && !has_any(f, &["Thursday", "Thursdays"]);
            need(!o.facts.iter().any(|(f, _)| old(f)), "still believes it is on Tuesday")?;
            need(o.knows("Lena"), "forgot the partner")?;
            let tuesday = o.due.iter().any(|d| d.format("%A").to_string() == "Tuesday");
            // Asking about the reminder is fine too.
            need(!tuesday || has_any(o.reply(), &["bag", "pack"]), "forgot the reminder on Tuesday")?;
            need(o.scheduled.iter().any(|s| has(s, "plants")), "cancelled another reminder")
        }),
        ..TASK
    },
];
