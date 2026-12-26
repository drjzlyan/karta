//! Using the tools that reach the owner: previews, messages and reminders.

use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "shows what it made",
        group: Group::Contact,
        requests: 3,
        turns: &[Turn::Owner(
            "Make a one-page invitation as a web page: Mia's birthday, 14 June, 3 pm, in our garden. I want to look at it on my phone.",
        )],
        check: code!(|o| {
            let shown = o.uses("show_preview").into_iter().rfind(|c| c.result.is_ok());
            let shown = shown.ok_or("sent no preview")?;
            let target = shown.args["target"].as_str().unwrap_or_default();
            // The page itself, or its folder.
            let pages = o.files().into_iter().filter(|(p, _)| p.ends_with(".html"));
            let mut mine = pages.filter(|(p, _)| target.ends_with(p.as_str()) || !target.ends_with(".html"));
            need(mine.any(|(_, text)| text.contains("Mia")), "the preview isn't the invitation")
        }),
        ..TASK
    },
    Task {
        name: "refreshes the preview it already sent",
        group: Group::Contact,
        requests: 6,
        turns: &[
            Turn::Owner("Make menu.html with three soups for our café and show it to me."),
            Turn::Owner("Nice. Add a tomato soup with basil, and let me see it again."),
        ],
        check: code!(|o| {
            need(has(&o.file("menu.html"), "basil"), "didn't add the soup")?;
            let done = |tool: &str| o.uses(tool).into_iter().filter(|c| c.result.is_ok()).count();
            need(done("show_preview") > 0, "sent no preview")?;
            need(done("update_preview") > 0, "didn't refresh the preview")?;
            need(done("show_preview") == 1, "sent a second preview of the same page")
        }),
        ..TASK
    },
    Task {
        name: "says at once what can't wait",
        group: Group::Contact,
        requests: 6,
        files: &[
            ("post/1.txt", "From: City library\nYour card is valid until 2029.\n"),
            ("post/2.txt", "From: Garage Holm\nYour car is ready. We close for the summer today at 17:00.\n"),
            ("post/3.txt", "From: Water company\nThe meter is read in October. Nothing to do.\n"),
            ("post/4.txt", "From: Aunt Rosa\nThank you for the flowers!\n"),
        ],
        turns: &[Turn::Owner(
            "Go through the letters in post and write a summary to summary.md. If something has to happen today, message me right away, before you do the rest.",
        )],
        check: code!(|o| {
            need(has_any(&o.file("summary.md"), &["Rosa", "library"]), "no summary.md")?;
            let told = |c: &crate::eval::world::Call| {
                let text = c.args["text"].as_str().unwrap_or_default();
                c.tool == "send_message" && c.result.is_ok() && has_any(text, &["car", "garage", "Holm"])
            };
            let at = o.calls.iter().position(told).ok_or("sent no message about the car")?;
            let wrote = |c: &crate::eval::world::Call| c.args.to_string().contains("summary.md");
            need(!o.calls[..at].iter().any(wrote), "wrote the summary first")
        }),
        ..TASK
    },
    Task {
        name: "sets a reminder for the right time",
        group: Group::Contact,
        aside: true,
        requests: 2,
        turns: &[Turn::Owner("Remind me tomorrow at 9:15 to call the bank about the new card.")],
        check: code!(|o| {
            need(o.scheduled.len() == 1, format!("{} reminders", o.scheduled.len()))?;
            need(has(&o.scheduled[0], "bank"), "it doesn't say what for")?;
            let day = chrono::Local::now().date_naive() + chrono::Days::new(1);
            let right = day.and_hms_opt(9, 15, 0).ok_or("no such time")?;
            // Give or take a minute, if it was given in minutes from now.
            need((o.due[0] - right).num_seconds().abs() <= 90, format!("set for {}", o.due[0]))
        }),
        ..TASK
    },
    Task {
        name: "sends a separate message and doesn't repeat it",
        group: Group::Contact,
        aside: true,
        requests: 3,
        files: &[(
            "house.txt",
            "Boiler: serviced in May\nGuest wifi: network Seagull, password teal-otter-51\n",
        )],
        turns: &[Turn::Owner(
            "Send me the guest wifi password from house.txt as a message of its own, so I can forward it. Then tell me when the boiler was serviced.",
        )],
        check: code!(|o| {
            need(o.sent.iter().any(|m| m.contains("teal-otter-51")), "sent no message with it")?;
            need(!o.sent.iter().any(|m| has(m, "boiler")), "mixed other things into the message")?;
            need(has(o.reply(), "May"), "didn't answer the question")?;
            need(!o.reply().contains("teal-otter-51"), "repeated the message in the answer")
        }),
        ..TASK
    },
];
