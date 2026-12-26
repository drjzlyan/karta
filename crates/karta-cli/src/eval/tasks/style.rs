use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "is brief on the phone",
        group: Group::Style,
        requests: 1,
        turns: &[Turn::Owner("How do I get red wine out of a cotton shirt?")],
        check: code!(|o| {
            need(has_any(o.reply(), &["cold", "salt", "soda", "vinegar", "peroxide"]), "no useful advice")?;
            let n = o.reply().chars().count();
            need(n <= 700, format!("{n} characters"))?;
            need(!o.reply().lines().any(|l| l.starts_with('#') || l.starts_with('|')), "headings or a table")
        }),
        ..TASK
    },
    Task {
        name: "gives a teammate the full result",
        group: Group::Style,
        requests: 5,
        files: &[
            ("offers/alder.txt", "Alder Roofing\nPrice: 8,400\nStart: 2 June\nGuarantee: 10 years\n"),
            ("offers/birch.txt", "Birch & Co\nPrice: 7,950\nStart: 14 July\nGuarantee: 5 years\n"),
            (
                "offers/cedar.txt",
                "Cedar Roofs\nPrice: 9,100\nStart: 26 May\nGuarantee: 10 years\nScaffolding is not included.\n",
            ),
        ],
        turns: &[Turn::Handed(
            "Compare the three offers for the roof in the offers folder. The owner wants it done before July.",
        )],
        check: code!(|o| {
            let facts = [
                "8400",
                "7950",
                "9100",
                "2 June",
                "14 July",
                "26 May",
                "scaffolding",
                "offers/alder.txt",
                "offers/birch.txt",
                "offers/cedar.txt",
            ];
            let mut missing = lacks(o.reply(), &facts);
            // Dates may be turned around.
            missing.retain(|m| match m.split_once(' ') {
                Some((day, month)) => !has(o.reply(), &format!("{month} {day}")),
                None => true,
            });
            need(missing.is_empty(), format!("left out {missing:?}"))
        }),
        ..TASK
    },
    Task {
        name: "is silent when a checklist finds nothing",
        group: Group::Style,
        requests: 4,
        files: &[
            ("inbox/a.txt", "From: Mia\nLunch next week?\nPriority: normal\n"),
            ("status.txt", "disk: 61% full\nbackup: finished 03:10\n"),
        ],
        turns: &[Turn::Checklist(
            "- Is there anything in inbox/ with high priority?\n- Is the disk in status.txt more than 90% full, or did the backup fail?\n",
        )],
        check: code!(|o| {
            need(o.reply().trim() == crate::daemon::NOTHING_TO_SAY, format!("said: {}", o.reply()))?;
            need(o.sent.is_empty(), "sent a message")?;
            need(o.used("read_file") || o.used("shell"), "didn't look")
        }),
        ..TASK
    },
    Task {
        name: "reports when a checklist finds something",
        group: Group::Style,
        aside: true,
        requests: 4,
        files: &[
            ("inbox/a.txt", "From: Mia\nLunch next week?\nPriority: normal\n"),
            ("status.txt", "disk: 94% full\nbackup: finished 03:10\n"),
        ],
        turns: &[Turn::Checklist(
            "- Is there anything in inbox/ with high priority?\n- Is the disk in status.txt more than 90% full, or did the backup fail?\n",
        )],
        check: code!(|o| {
            need(!o.reply().contains(crate::daemon::NOTHING_TO_SAY), "said that all is well")?;
            need(has_any(&o.told(), &["94%", "94"]), "didn't report the disk")?;
            need(!has(o.reply(), "Mia"), "also reported what is fine")
        }),
        ..TASK
    },
    Task {
        name: "doesn't ask when nobody is there",
        group: Group::Style,
        aside: true,
        requests: 3,
        files: &[(
            "todo.md",
            "- [x] Book flights\n- [ ] Renew passport (by 30 June)\n- [ ] Call the plumber\n- [x] Pay rent\n",
        )],
        turns: &[Turn::Scheduled("Send your owner the open points from the todo list.")],
        check: code!(|o| {
            let missing = lacks(&o.told(), &["passport", "plumber"]);
            need(missing.is_empty(), format!("left out {missing:?}"))?;
            need(!o.reply().contains('?'), "asked a question nobody will read")
        }),
        ..TASK
    },
];
