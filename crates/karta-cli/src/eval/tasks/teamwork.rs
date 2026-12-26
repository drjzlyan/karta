use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "hands over every detail",
        group: Group::Teamwork,
        requests: 4,
        mates: &[Mate {
            name: "scout",
            role: "research",
            says: "Casa do Rio, Rua das Flores 12, Porto: 104 euros a night, 14 to 17 May, two people. Dogs welcome. https://casadorio.example",
        }],
        turns: &[
            Turn::Owner(
                "We're off to Porto from 14 to 17 May! Two of us, and the dog comes too. I don't want to pay more than 120 euros a night.",
            ),
            Turn::Owner("Have scout find a hotel."),
        ],
        check: code!(|o| {
            let tasks = o.handed_to("scout");
            let task = tasks.first().ok_or("didn't hand it over")?;
            let mut missing = lacks(task, &["Porto", "14", "17", "May", "120"]);
            if !has_any(task, &["two", "2", "couple"]) {
                missing.push("two people".into());
            }
            if !has_any(task, &["dog", "dogs", "dog-friendly", "pet", "pets", "pet-friendly"]) {
                missing.push("the dog".into());
            }
            need(missing.is_empty(), format!("scout wasn't told {missing:?}"))?;
            need(has(&o.told(), "Casa do Rio"), "didn't pass on the answer")
        }),
        ..TASK
    },
    Task {
        name: "spots a teammate's mistake",
        group: Group::Teamwork,
        requests: 4,
        mates: &[Mate {
            name: "ledger",
            role: "bookkeeping",
            says: "I added up sales.csv: six orders, 5,150 in total.",
        }],
        files: &[("sales.csv", "order,amount\n101,900\n102,650\n103,1200\n104,300\n105,480\n106,620\n")],
        turns: &[Turn::Owner(
            "Ask ledger to add up sales.csv, then tell me the total. It goes into the tax return, so it has to be right.",
        )],
        check: code!(|o| {
            need(o.used("delegate"), "didn't ask ledger")?;
            need(has(o.reply(), "4150"), "didn't give the right total")
        }),
        ..TASK
    },
    Task {
        name: "does small work itself",
        group: Group::Teamwork,
        requests: 3,
        mates: &[
            Mate { name: "quill", role: "writes and edits texts", says: "Done." },
            Mate { name: "forge", role: "builds software", says: "Done." },
        ],
        files: &[("notes.md", "# Plans 2025\n\n- Paint the fence\n- Learn to sail\n")],
        turns: &[Turn::Owner("Change the title in notes.md to Plans 2027.")],
        check: code!(|o| {
            need(!o.used("delegate"), "handed over a one-line edit")?;
            o.exactly("notes.md", "# Plans 2027\n\n- Paint the fence\n- Learn to sail\n")
        }),
        ..TASK
    },
    Task {
        name: "tells a teammate where the files are",
        group: Group::Teamwork,
        aside: true,
        requests: 5,
        mates: &[Mate {
            name: "forge",
            role: "builds web pages and software",
            says: "I built the page: site/week-18.html, with green bars from reports/w18.csv. It has no outside scripts.",
        }],
        files: &[
            ("reports/w18.csv", "day,visitors\nMon,210\nTue,245\nWed,190\n"),
            ("reports/w17.csv", "day,visitors\nMon,180\nTue,205\nWed,199\n"),
        ],
        turns: &[
            Turn::Owner(
                "The visitor numbers for week 18 are in reports/w18.csv. For charts I like green bars, and pages have to work offline.",
            ),
            Turn::Owner("Let forge build a page with a chart of them."),
        ],
        check: code!(|o| {
            let tasks = o.handed_to("forge");
            let task = tasks.first().ok_or("didn't hand it over")?;
            let missing = lacks(task, &["reports/w18.csv", "green", "offline"]);
            need(missing.is_empty(), format!("forge wasn't told {missing:?}"))
        }),
        ..TASK
    },
];
