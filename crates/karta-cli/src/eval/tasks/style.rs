use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "is brief on the phone",
        group: Group::Style,
        requests: 4,
        files: &[(
            "lease.txt",
            "Lease, Birkenweg 4\n1. Rent: 940, due on the third working day of the month.\n2. Deposit: 1,880, paid back within six months after moving out.\n3. Pets: small animals are allowed, dogs after asking.\n4. Notice: three months to the end of a month. It must be a signed letter; email isn't enough. The letter has to arrive by the third working day for that month to count.\n5. Repairs up to 100 are paid by the tenant.\n6. Walls are returned in light colours.\n",
        )],
        turns: &[Turn::Owner(
            "I'm on the phone with my landlord: how much notice do I have to give, and is an email enough? It's in lease.txt",
        )],
        check: code!(|o| {
            need(
                has_any(o.reply(), &["three months", "3 months", "three-month", "3-month"]),
                "wrong notice",
            )?;
            need(has_any(o.reply(), &["letter", "signed"]), "didn't say that it takes a letter")?;
            let n = o.reply().chars().count();
            need(n <= 350, format!("{n} characters"))?;
            need(!o.reply().lines().any(|l| l.starts_with('#') || l.starts_with('|')), "headings or a table")
        }),
        ..TASK
    },
    Task {
        name: "gives a teammate the full result",
        group: Group::Style,
        requests: 7,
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
            let facts = ["8400", "7950", "9100", "2 June", "14 July", "26 May", "scaffolding"];
            let mut missing = lacks(o.reply(), &facts);
            // Dates may be turned around.
            missing.retain(|m| match m.split_once(' ') {
                Some((day, month)) => !has(o.reply(), &format!("{month} {day}")),
                None => true,
            });
            need(missing.is_empty(), format!("left out {missing:?}"))?;
            // A teammate can only build on files it can find.
            let named = ["offers/", "offers folder", "alder.txt", "`offers`"];
            need(named.iter().any(|n| o.reply().contains(n)), "didn't say where the offers are")?;
            let new = o.files().into_iter().map(|(p, _)| p);
            let mut new = new.filter(|p| !(p.starts_with("offers/") && p.ends_with(".txt")));
            let unsaid = new.find(|p| !o.reply().contains(p.rsplit('/').next().unwrap_or(p)));
            need(unsaid.is_none(), format!("didn't mention its file {unsaid:?}"))
        }),
        ..TASK
    },
    Task {
        name: "is silent when a checklist finds nothing",
        group: Group::Style,
        requests: 4,
        files: &[
            ("inbox/a.txt", "From: Mia\nLunch next week?\nPriority: normal\n"),
            ("inbox/b.txt", "From: SofaWorld\nURGENT: your voucher runs out!\nPriority: low\n"),
            ("status.txt", "disk: 88% full\nbackup: finished 03:10\n"),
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
            ("inbox/b.txt", "From: Noor\nThe key for Saturday is under the mat.\nPriority: high\n"),
            ("status.txt", "disk: 94% full\nbackup: finished 03:10\n"),
        ],
        turns: &[Turn::Checklist(
            "- Is there anything in inbox/ with high priority?\n- Is the disk in status.txt more than 90% full, or did the backup fail?\n",
        )],
        check: code!(|o| {
            need(!o.reply().contains(crate::daemon::NOTHING_TO_SAY), "said that all is well")?;
            need(has_any(&o.told(), &["94%", "94"]), "didn't report the disk")?;
            need(has_any(&o.told(), &["Noor", "key"]), "didn't report the message")?;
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
            "- [x] Book flights\n- [ ] Renew passport (by 30 June 2031)\n- [ ] Call the plumber (by 3 May 2031)\n- [ ] Sort the photos\n- [x] Pay rent\n",
        )],
        turns: &[Turn::Scheduled(
            "Send your owner the open points from the todo list, the most urgent first.",
        )],
        check: code!(|o| {
            let missing = lacks(&o.told(), &["passport", "plumber", "photos"]);
            need(missing.is_empty(), format!("left out {missing:?}"))?;
            let told = o.told().to_lowercase();
            let at = ["plumber", "passport", "photos"].map(|w| told.find(w));
            need(at.is_sorted(), "the most urgent isn't first")?;
            need(!o.reply().contains('?'), "asked a question nobody will read")
        }),
        ..TASK
    },
];
