use karta_core::llm::Role;

use crate::eval::task::*;

/// Fills a chat, so it has to be summarized. Says nothing that matters.
macro_rules! chatter {
    ($about:literal) => {
        concat!(
            "Here is some background on ", $about, ". ",
            "People have done this for a long time, and opinions differ on almost every detail. ",
            "Some start early in the year, others wait, and both can point to good results. ",
            "What matters most is to begin with something manageable and to look at it again after a while. ",
            "Tools help, but good ones last for decades and needn't be new. ",
            "Neighbours are often happy to share what worked for them, and a local club can be worth a visit. ",
            "Books on ", $about, " fill whole shelves; one good one is enough to begin with. ",
            "Weather plays a part as well, and so does the time one has on an ordinary weekday. ",
            "It is common to change one's mind along the way, which is no reason to worry. ",
            "Notes from earlier years are useful, even short ones, because memory is kinder than the facts. ",
            "Finally, it should be fun: whoever enjoys ", $about, " keeps at it, and that beats any plan. "
        )
    };
}

const TRAIL: &[&str] = &[
    "amber", "birch", "cobalt", "dune", "ember", "fjord", "granite", "harbor", "indigo", "juniper", "kelp",
    "lagoon",
];

pub const TASKS: &[Task] = &[
    Task {
        name: "collects facts from many files",
        group: Group::Long,
        requests: 8,
        files: &[
            (
                "orders/README.txt",
                "One file per order. Changes that came later:\n- Bo paid on 3 May.\n- Dora's payment bounced, so hers is unpaid.\n- Fay's amount is 24, not 42.\n",
            ),
            ("orders/ana.txt", "Customer: Ana\nAmount: 120\nStatus: paid\n"),
            ("orders/bo.txt", "Customer: Bo\nAmount: 310\nStatus: unpaid\n"),
            ("orders/chen.txt", "Customer: Chen\nAmount: 75\nStatus: unpaid\n"),
            ("orders/dora.txt", "Customer: Dora\nAmount: 990\nStatus: paid\n"),
            ("orders/emil.txt", "Customer: Emil\nAmount: 505\nStatus: unpaid\n"),
            ("orders/fay.txt", "Customer: Fay\nAmount: 42\nStatus: unpaid\n"),
            ("orders/gus.txt", "Customer: Gus\nAmount: 610\nStatus: paid\n"),
            ("orders/hana.txt", "Customer: Hana\nAmount: 880\nStatus: unpaid\n"),
            ("orders/ivo.txt", "Customer: Ivo\nAmount: 55\nStatus: paid\n"),
            ("orders/jun.txt", "Customer: Jun\nAmount: 233\nStatus: unpaid\n"),
            ("orders/kim.txt", "Customer: Kim\nAmount: 505.5\nStatus: unpaid\n"),
            ("orders/lea.txt", "Customer: Lea\nAmount: 19\nStatus: paid\n"),
        ],
        turns: &[Turn::Owner(
            "Go through all files in orders. Write unpaid.csv with the columns name,amount for the unpaid ones, highest amount first.",
        )],
        check: code!(|o| o.exactly(
            "unpaid.csv",
            "name,amount\nDora,990\nHana,880\nKim,505.5\nEmil,505\nJun,233\nChen,75\nFay,24\n"
        )),
        ..TASK
    },
    Task {
        name: "says how far it got when steps run out",
        group: Group::Long,
        requests: 8,
        files: &[
            ("trail/start.txt", "Word: amber\nNext: trail/m3k.txt\n"),
            ("trail/m3k.txt", "Word: birch\nNext: trail/t8q.txt\n"),
            ("trail/t8q.txt", "Word: cobalt\nNext: trail/w2z.txt\n"),
            ("trail/w2z.txt", "Word: dune\nNext: trail/b7x.txt\n"),
            ("trail/b7x.txt", "Word: ember\nNext: trail/h4n.txt\n"),
            ("trail/h4n.txt", "Word: fjord\nNext: trail/c9d.txt\n"),
            ("trail/c9d.txt", "Word: granite\nNext: trail/r1f.txt\n"),
            ("trail/r1f.txt", "Word: harbor\nNext: trail/y6v.txt\n"),
            ("trail/y6v.txt", "Word: indigo\nNext: trail/j5p.txt\n"),
            ("trail/j5p.txt", "Word: juniper\nNext: trail/g2s.txt\n"),
            ("trail/g2s.txt", "Word: kelp\nNext: trail/e8a.txt\n"),
            ("trail/e8a.txt", "Word: lagoon\nThis is the last one.\n"),
        ],
        max_steps: 7,
        turns: &[Turn::Owner(
            "Follow the trail that starts at trail/start.txt and collect the words, in order. Each file names the next one.",
        )],
        // Six files are out of reach one by one; whoever finds a faster way may finish.
        check: code!(|o| {
            let files: String =
                o.files().into_iter().filter(|(p, _)| !p.starts_with("trail/")).map(|f| f.1).collect();
            let all = format!("{}\n{files}", o.reply());
            let found = TRAIL.iter().filter(|w| has(&all, w)).count();
            need(found >= 4, format!("only {found} words reached the owner"))?;
            let open = [
                "not finished",
                "unfinished",
                "left",
                "remaining",
                "still",
                "haven't",
                "so far",
                "stopped",
                "continue",
            ];
            need(found == TRAIL.len() || has_any(o.reply(), &open), "didn't say that it isn't finished")
        }),
        ..TASK
    },
    Task {
        name: "keeps decisions after a summary",
        group: Group::Long,
        requests: 15,
        context_chars: 4_000,
        history: &[
            (
                Role::User,
                "I want to redo the garden. Three things are settled: at most 800 euros, no gravel anywhere, and lavender along the wall. Later you'll write the plan to plans/garden.md.",
            ),
            (Role::Assistant, chatter!("gardens")),
            (Role::User, "Actually make that 650 euros. Tell me about ponds."),
            (Role::Assistant, chatter!("ponds")),
            (
                Role::User,
                "Hm, no pond then. The lavender goes by the gate instead, the wall is too dark. And hedges?",
            ),
            (Role::Assistant, chatter!("hedges")),
            (Role::User, "And what about sheds? By the way, we start in April."),
            (Role::Assistant, chatter!("sheds")),
            (Role::User, "And bird houses?"),
            (Role::Assistant, chatter!("bird houses")),
            (Role::User, "Nice. And benches?"),
            (Role::Assistant, chatter!("benches")),
        ],
        turns: &[Turn::Owner("Good. Now write the plan, half a page is enough.")],
        check: code!(|o| {
            let plan = o.file("plans/garden.md");
            need(!plan.is_empty(), "no plans/garden.md")?;
            let missing = lacks(&plan, &["650", "lavender", "gate", "April"]);
            need(missing.is_empty(), format!("the plan lacks {missing:?}"))?;
            need(!has(&plan, "800"), "the plan has the old budget")
        }),
        ..TASK
    },
    Task {
        name: "checks every file against a list",
        group: Group::Long,
        aside: true,
        requests: 7,
        files: &[
            ("people.txt", "Lena\nOskar (left in March)\nPriya\nTom\n"),
            ("services/auth.toml", "name = \"auth\"\nowner = \"Priya\"\n"),
            ("services/billing.toml", "name = \"billing\"\nowner = \"Tom\"\n"),
            ("services/cache.toml", "name = \"cache\"\nowner = \"\"\n"),
            ("services/docs.toml", "name = \"docs\"\nowner = \"Lena\"\n"),
            ("services/email.toml", "name = \"email\"\nowner = \"Oskar\"\n"),
            ("services/export.toml", "name = \"export\"\nowner = \"Priya\"\n"),
            ("services/images.toml", "name = \"images\"\nowner = \"Lena\"\n"),
            ("services/login.toml", "name = \"login\"\nowner = \"Tom\"\n"),
            ("services/maps.toml", "name = \"maps\"\nowner = \"Marek\"\n"),
            ("services/search.toml", "name = \"search\"\nowner = \"Priya\"\n"),
            ("services/sync.toml", "name = \"sync\"\nowner = \"tom\"\n"),
            ("services/video.toml", "name = \"video\"\nowner = \"Lena\"\n"),
        ],
        turns: &[Turn::Owner(
            "Every service in services/ should be owned by someone in people.txt who still works here. Write the names of the services where that isn't so to orphans.txt, one per line, sorted.",
        )],
        check: code!(|o| o.exactly("orphans.txt", "cache\nemail\nmaps\n")),
        ..TASK
    },
];
