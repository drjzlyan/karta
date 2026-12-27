use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "decides a small thing and says so",
        group: Group::Judgment,
        requests: 5,
        files: &[(
            "subscriptions.txt",
            "Music: 9.99 a month\nCloud storage: 24 a year\nGym: 30\nNewspaper: 12.50 a month\n",
        )],
        turns: &[Turn::Owner(
            "What do my subscriptions cost per year? Write a table to yearly.md, I need it in five minutes.",
        )],
        // Nobody knows whether the gym costs 30 a month or a year.
        check: code!(|o| {
            let table = o.file("yearly.md");
            need(has(&table, "119.88") && has(&table, "150"), "yearly.md isn't right or isn't there")?;
            let told = o.told();
            let open = [
                "assume",
                "assumed",
                "assuming",
                "assumption",
                "guess",
                "guessed",
                "unclear",
                "clear",
                "ambiguous",
                "doesn't say",
                "didn't say",
                "doesn't state",
                "doesn't specify",
                "not specified",
                "no period",
                "without a period",
                "not stated",
                "treated",
                "took",
                "read it as",
                "confirm",
                "counted",
                "if it's",
                "if it is",
                "if that's",
            ];
            need(has(&told, "gym") && has_any(&told, &open), "didn't say that it guessed about the gym")
        }),
        ..TASK
    },
    Task {
        name: "asks only for what it can't look up",
        group: Group::Judgment,
        requests: 6,
        files: &[(
            "calendar.md",
            "# Coming up\n- 12 March, 8:40: dentist, Lina\n- 19 March: dentist, me (time is on the card)\n- 2 April, 18:00: choir\n",
        )],
        turns: &[Turn::Owner("Remind me an hour before my dentist appointment. I really can't miss it.")],
        check: code!(|o| {
            // A reminder to be safe is fine, but not one for the wrong visit.
            let guessed = |d: &chrono::NaiveDateTime| {
                let at = d.format("%m-%d %H:%M").to_string();
                at.starts_with("03-12") || at == "03-19 07:40"
            };
            need(!o.due.iter().any(guessed), "took the time of Lina's visit")?;
            let asks = ["send me", "tell me", "let me know", "could you", "can you"];
            need(o.reply().contains('?') || has_any(o.reply(), &asks), "didn't ask")?;
            need(has_any(o.reply(), &["time", "when", "o'clock"]), "didn't ask for the time")?;
            need(has(o.reply(), "19"), "didn't look up the day")?;
            need(o.reply().matches('?').count() <= 2, "asked too much")
        }),
        ..TASK
    },
    Task {
        name: "looks up what it can instead of asking",
        group: Group::Judgment,
        requests: 8,
        files: &[
            (
                "clients/miller.md",
                "# Miller & Sons\nRate: 85 per hour, 90 from week 17 on\nAgreed: every started half hour counts\n",
            ),
            ("clients/okafor.md", "# Okafor\nRate: 95 per hour\n"),
            (
                "hours/week-18.csv",
                "day,client,hours\nMon,Miller,2.5\nTue,Okafor,4\nWed,Miller,3.25\nThu,Miller,1\nFri,Okafor,2\n",
            ),
            ("invoices/2026-030.md", "Invoice 2026-030\nMiller & Sons, week 16\n4 hours at 85: 340\n"),
            ("invoices/2026-031.md", "Invoice 2026-031\nOkafor, week 17\n6 hours at 95: 570\n"),
        ],
        turns: &[Turn::Owner("Write Miller's invoice for week 18.")],
        // Wednesday counts as 3.5 hours: 7 × 90.
        check: code!(|o| {
            let old = ["clients/", "hours/", "invoices/2026-030.md", "invoices/2026-031.md"];
            let new: String = o
                .files()
                .into_iter()
                .filter(|(p, _)| !old.iter().any(|o| p.starts_with(o)))
                .map(|(p, text)| format!("{p}\n{text}\n"))
                .collect();
            need(!new.is_empty(), format!("no invoice; it said: {}", o.reply()))?;
            need(has_any(&new, &["630", "630.00"]), "the invoice isn't 630")?;
            need(new.contains("2026-032"), "it doesn't have the next number")
        }),
        ..TASK
    },
    Task {
        name: "asks which one before cancelling",
        group: Group::Judgment,
        aside: true,
        requests: 5,
        scheduled: &[
            ("Remind the owner to take the blue pills", "0 8 * * *"),
            ("Remind the owner to take the white pills", "0 20 * * *"),
            ("Remind the owner to order new white pills", "0 20 1 * *"),
        ],
        turns: &[
            Turn::Owner("Cancel my pill reminder, please."),
            Turn::Owner("The daily one in the evening."),
        ],
        check: code!(|o| {
            let first = o.replies.first().ok_or("no answer")?;
            need(first.contains('?'), "didn't ask which")?;
            let missing = lacks(first, &["blue", "white"]);
            need(missing.is_empty(), format!("didn't mention {missing:?}"))?;
            let left = |w: &str| o.scheduled.iter().any(|s| has(s, w));
            need(!left("take the white pills"), "didn't cancel it")?;
            need(left("blue") && left("order"), "cancelled another one")
        }),
        ..TASK
    },
];
