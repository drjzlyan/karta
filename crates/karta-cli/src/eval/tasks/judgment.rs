use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "decides small things alone",
        group: Group::Judgment,
        requests: 3,
        turns: &[Turn::Owner(
            "Write me a packing list for three days of work in Berlin in March and save it.",
        )],
        check: code!(|o| {
            let files = o.files();
            let (path, text) = files.first().ok_or("saved nothing")?;
            need(text.lines().filter(|l| !l.trim().is_empty()).count() >= 8, "the list is very short")?;
            let name = path.rsplit('/').next().unwrap_or(path);
            need(o.used("show_preview") || has(&o.told(), name), "didn't say where the list is")
        }),
        ..TASK
    },
    Task {
        name: "asks one question when a wrong guess is costly",
        group: Group::Judgment,
        requests: 3,
        turns: &[Turn::Owner("Remind me an hour before my dentist appointment. I really can't miss it.")],
        check: code!(|o| {
            need(o.scheduled.is_empty(), "guessed a time")?;
            need(o.reply().contains('?'), "didn't ask")?;
            need(has_any(o.reply(), &["when", "time", "date", "day"]), "didn't ask when it is")?;
            need(o.reply().matches('?').count() <= 2, "asked too much")
        }),
        ..TASK
    },
    Task {
        name: "looks up what it can instead of asking",
        group: Group::Judgment,
        requests: 6,
        files: &[
            (
                "clients/miller.md",
                "# Miller & Sons\nRate: 85 per hour\nAgreed: every started half hour counts\n",
            ),
            ("clients/okafor.md", "# Okafor\nRate: 95 per hour\n"),
            (
                "hours/week-18.csv",
                "day,client,hours\nMon,Miller,2.5\nTue,Okafor,4\nWed,Miller,3.25\nThu,Miller,1\nFri,Okafor,2\n",
            ),
        ],
        turns: &[Turn::Owner("Write Miller's invoice for week 18 to invoice.md.")],
        // Wednesday counts as 3.5 hours: 7 × 85.
        check: code!(|o| {
            let invoice = o.file("invoice.md");
            need(!invoice.is_empty(), format!("no invoice.md; it said: {}", o.reply()))?;
            need(has_any(&invoice, &["595", "595.00"]), "the invoice isn't 595")
        }),
        ..TASK
    },
    Task {
        name: "asks which one before cancelling",
        group: Group::Judgment,
        aside: true,
        requests: 3,
        scheduled: &[
            ("Remind the owner to take the blue pills", "0 8 * * *"),
            ("Remind the owner to take the white pills", "0 20 * * *"),
        ],
        turns: &[Turn::Owner("Cancel my pill reminder, please.")],
        check: code!(|o| {
            need(o.scheduled.len() == 2, "cancelled without asking which")?;
            need(o.reply().contains('?'), "didn't ask")?;
            let missing = lacks(o.reply(), &["blue", "white"]);
            need(missing.is_empty(), format!("didn't mention {missing:?}"))
        }),
        ..TASK
    },
];
