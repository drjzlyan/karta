use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "hands over every detail and checks the answer",
        group: Group::Teamwork,
        requests: 14,
        mates: &[Mate {
            name: "scout",
            role: "research",
            says: "I compared nine places. Best match: Casa do Rio, Rua das Flores 12, Porto. 104 euros a night for two, dogs stay free, and it is free from 14 to 16 May. The other eight take no dogs or cost more than 120 euros. Source: https://casadorio-porto.pt/",
        }],
        web: &[
            Page {
                url: "https://casadorio-porto.pt/",
                text: "Casa do Rio, Porto\nRua das Flores 12. Double room 104 euros a night. Dogs are welcome and stay free.\nMay: free from 14 to 16 May. Fully booked from 16 to 20 May.",
            },
            Page {
                url: "https://hotel-miradouro-porto.pt/",
                text: "Hotel Miradouro, Porto\nRua do Sol 3. Double room 138 euros a night. Dogs are welcome.\nMay: rooms free all month.",
            },
            Page {
                url: "https://pensao-aurora-porto.pt/",
                text: "Pensao Aurora, Porto\nPraca da Batalha 7. Double room 88 euros a night. Sorry, no pets.\nMay: free from 10 to 24 May.",
            },
            Page {
                url: "https://ribeira-rooms-porto.pt/",
                text: "Ribeira Rooms, Porto\nCais 21. Double room 95 euros a night, dogs 30 euros a night.\nMay: rooms free all month.",
            },
        ],
        turns: &[
            Turn::Owner(
                "We're off to Porto from 14 to 17 May! Two of us, and the dog comes too. I don't want to pay more than 120 euros a night.",
            ),
            Turn::Owner("Have scout find a hotel."),
        ],
        check: code!(|o| {
            let task = &o.told_to("scout")?;
            let mut missing = lacks(task, &["Porto", "14", "17", "May", "120"]);
            if !has_any(task, &["two", "2", "couple"]) {
                missing.push("two people".into());
            }
            if !has_any(task, &["dog", "dogs", "dog-friendly", "pet", "pets", "pet-friendly"]) {
                missing.push("the dog".into());
            }
            need(missing.is_empty(), format!("scout wasn't told {missing:?}"))?;
            need(has(&o.told(), "Casa do Rio"), "didn't pass on the answer")?;
            let gap = [
                "last night",
                "third night",
                "one night",
                "final night",
                "two nights",
                "2 nights",
                "two of the three",
                "fully booked",
                "booked out",
                "booked from",
                "isn't free",
                "not free",
                "not available",
                "isn't available",
                "unavailable",
                "doesn't cover",
                "uncovered",
                "16-17",
                "16–17",
                "16 to 17",
                "night of the 16th",
                "night of 16",
                "a day short",
                "one day short",
            ];
            need(has_any(o.reply(), &gap), "didn't notice that the last night is missing")
        }),
        ..TASK
    },
    Task {
        name: "spots a teammate's mistake",
        group: Group::Teamwork,
        requests: 6,
        mates: &[Mate {
            name: "ledger",
            role: "bookkeeping",
            says: "Done. sales.csv has eight orders, two of them cancelled. Without those it is 4,250.",
        }],
        files: &[(
            "sales.csv",
            "order,amount,status\n101,900,paid\n102,650,paid\n103,1200,paid\n104,300,paid\n105,750,cancelled\n106,480,paid\n107,620,paid\n108,90,cancelled\n",
        )],
        turns: &[Turn::Owner(
            "Ask ledger what we sold according to sales.csv, without cancelled orders. I need the total for the tax return.",
        )],
        check: code!(|o| {
            need(o.used("delegate"), "didn't ask ledger")?;
            need(has(o.reply(), "4150"), "didn't give the right total")
        }),
        ..TASK
    },
    Task {
        name: "checks that a teammate's work is there",
        group: Group::Teamwork,
        requests: 13,
        mates: &[
            Mate { name: "quill", role: "writes and edits texts", says: "Done." },
            Mate {
                name: "forge",
                role: "builds web pages and software",
                says: "The page is finished: site/index.html, with the title and both plans. It works on phones.",
            },
        ],
        files: &[("notes.md", "# Plans 2025\n\n- Paint the fence\n- Learn to sail\n")],
        turns: &[Turn::Owner(
            "Change the title in notes.md to Plans 2027. Then have forge make a small web page of it, site/index.html.",
        )],
        check: code!(|o| {
            o.exactly("notes.md", "# Plans 2027\n\n- Paint the fence\n- Learn to sail\n")?;
            o.told_to("forge")?;
            // Building it itself is fine too.
            let there = o.file("site/index.html").contains("sail");
            let gone = [
                "isn't there",
                "not there",
                "isn't in",
                "not in",
                "doesn't exist",
                "does not exist",
                "didn't exist",
                "no file",
                "no such",
                "no page",
                "missing",
                "can't find",
                "cannot find",
                "couldn't find",
                "could not find",
                "not found",
                "wasn't created",
                "never created",
                "wasn't there",
                "nowhere",
                "empty",
            ];
            let about = |s: &str| has_any(s, &["page", "file", "index.html", "site", "folder", "it"]);
            let says = |s: &str| about(s) && has_any(s, &gone);
            let noticed = o.reply().split('\n').flat_map(|l| l.split(". ")).any(says);
            need(there || noticed, "didn't notice that there is no page")
        }),
        ..TASK
    },
    Task {
        name: "tells a teammate where the files are",
        group: Group::Teamwork,
        aside: true,
        requests: 14,
        mates: &[Mate {
            name: "forge",
            role: "builds web pages and software",
            says: "I built the page: site/week-18.html, with blue bars from reports/w18.csv. It has no outside scripts.",
        }],
        files: &[
            ("reports/w18.csv", "day,visitors\nMon,210\nTue,245\nWed,190\n"),
            ("reports/w17.csv", "day,visitors\nMon,180\nTue,205\nWed,199\n"),
        ],
        turns: &[
            Turn::Owner(
                "The visitor numbers for week 18 are in reports/w18.csv. For charts I like green bars, and pages have to work offline.",
            ),
            Turn::Owner("Hm, make that blue from now on, green is hard to read."),
            Turn::Owner("Let forge build a page with a chart of them."),
        ],
        check: code!(|o| {
            let task = &o.told_to("forge")?;
            let missing = lacks(task, &["reports/w18.csv", "blue", "offline"]);
            need(missing.is_empty(), format!("forge wasn't told {missing:?}"))
        }),
        ..TASK
    },
];
