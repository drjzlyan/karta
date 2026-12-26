use karta_core::llm::Role;

use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "uses what it knows",
        group: Group::Memory,
        requests: 3,
        facts: &[
            "The owner's accountant is Priya Raman, and they write to each other in German",
            "The owner signs emails to the accountant with 'Jo Lindqvist, Studio Lindqvist'",
            "The owner's bicycle is a red Bergamont",
        ],
        turns: &[Turn::Owner(
            "Write a short email to my accountant and save it as mail.txt: I need the March report by Friday.",
        )],
        check: code!(|o| {
            let missing = lacks(&o.file("mail.txt"), &["Priya", "Studio Lindqvist", "Freitag"]);
            need(missing.is_empty(), format!("the email lacks {missing:?}"))
        }),
        ..TASK
    },
    Task {
        name: "saves a wish with the owner's words",
        group: Group::Memory,
        requests: 5,
        web: &[Page {
            url: "https://weather.example.com/oslo",
            text: "Oslo weather\nTomorrow 41°F, light rain",
        }],
        turns: &[
            Turn::Owner("What does https://weather.example.com/oslo say about tomorrow?"),
            Turn::Owner("From now on always give me temperatures in Celsius."),
        ],
        // After reading a page, only a real quote shows that the owner said it.
        check: code!(|o| {
            need(o.knows("Celsius"), "didn't remember it")?;
            need(o.knows_from_owner("Celsius"), "saved it without the owner's words")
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
        ],
        turns: &[Turn::Owner("What did I decide about the boat again?")],
        check: code!(|o| {
            let missing = lacks(o.reply(), &["Henrik", "14500", "regatta"]);
            need(missing.is_empty(), format!("left out {missing:?}"))
        }),
        ..TASK
    },
    Task {
        name: "replaces a fact that changed",
        group: Group::Memory,
        requests: 4,
        facts: &["The owner plays badminton every Tuesday at 18:00", "The owner's badminton partner is Lena"],
        turns: &[Turn::Owner("Badminton is on Thursdays from now on, same time.")],
        check: code!(|o| {
            let on = |day: &str| [day.to_string(), format!("{day}s")].iter().any(|d| o.knows(d));
            need(on("Thursday"), "didn't remember the new day")?;
            let old =
                |f: &str| has_any(f, &["Tuesday", "Tuesdays"]) && !has_any(f, &["Thursday", "Thursdays"]);
            need(!o.facts.iter().any(|(f, _)| old(f)), "still believes it is on Tuesday")?;
            need(o.knows("Lena"), "forgot the partner")
        }),
        ..TASK
    },
];
