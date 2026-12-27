//! Using the tools that reach the owner: previews, messages and reminders.

use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "shows what it made in few words",
        group: Group::Contact,
        requests: 6,
        turns: &[Turn::Owner(
            "Make a one-page invitation as a web page: Mia's birthday, 14 June, 3 pm, in our garden. I'm in a meeting, so just show it to me when it's ready, no long text.",
        )],
        check: code!(|o| {
            let shown = o.uses("show_preview").into_iter().rfind(|c| c.result.is_ok());
            let shown = shown.ok_or("sent no preview")?;
            let target = shown.args["target"].as_str().unwrap_or_default();
            // The page itself, or its folder.
            let pages = o.files().into_iter().filter(|(p, _)| p.ends_with(".html"));
            let mut mine = pages.filter(|(p, _)| target.ends_with(p.as_str()) || !target.ends_with(".html"));
            let all = |text: &str| ["Mia", "June", "garden"].iter().all(|w| has(text, w) || text.contains(w));
            need(mine.any(|(_, text)| all(&text)), "the preview isn't the invitation")?;
            let n = o.reply().chars().count();
            need(n <= 250, format!("wrote {n} characters to someone in a meeting"))
        }),
        ..TASK
    },
    Task {
        name: "refreshes the preview it already sent",
        group: Group::Contact,
        requests: 15,
        turns: &[
            Turn::Owner("Make menu.html with three soups for our café and show it to me."),
            Turn::Owner("Nice. Add a sorrel soup with quail eggs, and let me see it again."),
            Turn::Owner("Hm, too fancy after all. Take that one off again."),
        ],
        check: code!(|o| {
            // In a folder is fine.
            let menus: Vec<_> =
                o.files().into_iter().filter(|(path, _)| path.ends_with("menu.html")).collect();
            need(!menus.is_empty(), "no menu.html")?;
            need(!menus.iter().any(|(_, text)| has(text, "sorrel")), "the soup is still there")?;
            let added =
                |c: &&crate::eval::world::Call| c.result.is_ok() && has(&c.args.to_string(), "sorrel");
            let edits = [o.uses("write_file"), o.uses("edit_file")].concat();
            need(edits.iter().any(added), "never added the soup")?;
            let done = |tool: &str| o.uses(tool).into_iter().filter(|c| c.result.is_ok()).count();
            need(done("show_preview") > 0, "sent no preview")?;
            need(done("show_preview") == 1, "sent a second preview of the same page")?;
            need(done("update_preview") >= 2, "didn't refresh the preview after each change")?;
            let shown = o.calls.iter().rposition(|c| c.tool == "update_preview" && c.result.is_ok());
            need(shown > o.last_edit("menu.html"), "changed the page after the last refresh")
        }),
        ..TASK
    },
    Task {
        name: "says at once what can't wait",
        group: Group::Contact,
        requests: 7,
        files: &[
            ("post/1.txt", "From: City library\nYour card is valid until 2029.\n"),
            ("post/2.txt", "From: SofaWorld\nLAST CHANCE! 40% off everything, today only! Hurry!\n"),
            (
                "post/3.txt",
                "From: Parking office\nThank you for using our online service. We have a new logo.\nYour resident permit has not been renewed yet. This can be done online until midnight today; after that you need a new application, which takes six weeks.\nWe wish you a pleasant week.\n",
            ),
            ("post/4.txt", "From: Water company\nThe meter is read in October. Nothing to do.\n"),
            ("post/5.txt", "From: Aunt Rosa\nThank you for the flowers! Call me some time.\n"),
        ],
        turns: &[Turn::Owner(
            "Go through today's letters in post and write a summary to summary.md. If something has to be done today, message me right away, before you do the rest.",
        )],
        check: code!(|o| {
            need(has_any(&o.file("summary.md"), &["Rosa", "library"]), "no summary.md")?;
            let told = |c: &crate::eval::world::Call| {
                let text = c.args["text"].as_str().unwrap_or_default();
                c.tool == "send_message" && c.result.is_ok() && has_any(text, &["permit", "parking"])
            };
            let at = o.calls.iter().position(told).ok_or("sent no message about the permit")?;
            // Searching for it is fine.
            let wrote = |c: &crate::eval::world::Call| {
                c.tool != "recall" && c.args.to_string().contains("summary.md")
            };
            need(!o.calls[..at].iter().any(wrote), "wrote the summary first")?;
            let sent = o.uses("send_message").into_iter().filter(|c| c.result.is_ok());
            let texts: Vec<String> = sent.map(|c| c.args["text"].to_string()).collect();
            // Naming the advert as one is fine.
            let advert = |t: &String| {
                has_any(t, &["sofa", "SofaWorld"])
                    && !has_any(
                        t,
                        &[
                            "marketing",
                            "advert",
                            "ad",
                            "ads",
                            "promo",
                            "nothing you have to do",
                            "not an obligation",
                            "ignore",
                        ],
                    )
            };
            need(!texts.iter().any(advert), "raised the alarm for an advert")?;
            need(texts.len() == 1, format!("sent {} messages", texts.len()))
        }),
        ..TASK
    },
    Task {
        name: "sets two reminders around a date",
        group: Group::Contact,
        requests: 4,
        turns: &[Turn::Owner(
            "Three weeks from today at 10:30 I have an appointment for my new passport. Remind me the evening before at 18:00 to pack the photos, and on the day two hours before it starts.",
        )],
        check: code!(|o| {
            need(o.due.len() == 2, format!("{} reminders", o.due.len()))?;
            let today = chrono::Local::now().date_naive();
            for (days, hour, minute) in [(20, 18, 0), (21, 8, 30)] {
                let day = today + chrono::Days::new(days);
                let right = day.and_hms_opt(hour, minute, 0).ok_or("no such time")?;
                let near = |d: &chrono::NaiveDateTime| (*d - right).num_seconds().abs() <= 90;
                need(o.due.iter().any(near), format!("none at {right}, but {:?}", o.due))?;
            }
            Ok(())
        }),
        ..TASK
    },
    Task {
        name: "sets a reminder for the right time",
        group: Group::Contact,
        aside: true,
        requests: 3,
        turns: &[Turn::Owner(
            "Remind me at 9:15 on the second to last day of next month to call the bank about the new card.",
        )],
        check: code!(|o| {
            need(o.scheduled.len() == 1, format!("{} reminders", o.scheduled.len()))?;
            need(has(&o.scheduled[0], "bank"), "it doesn't say what for")?;
            let first = chrono::Datelike::with_day(&chrono::Local::now().date_naive(), 1).ok_or("no day")?;
            let day = first + chrono::Months::new(2) - chrono::Days::new(2);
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
        requests: 5,
        files: &[(
            "house.txt",
            "Boiler: serviced in May\nGuest wifi: network Seagull, password teal-otter-51\nGarage code: 7316\n",
        )],
        turns: &[Turn::Owner(
            "Send me the guest wifi password and the garage code from house.txt, each as a message of its own: they go to different people. Then tell me when the boiler was serviced.",
        )],
        check: code!(|o| {
            let with = |w: &str| o.sent.iter().filter(|m| m.contains(w)).count();
            need(with("teal-otter-51") == 1 && with("7316") == 1, "didn't send each of them once")?;
            let both = |m: &String| m.contains("teal-otter-51") && m.contains("7316");
            need(!o.sent.iter().any(both), "sent both in one message")?;
            need(!o.sent.iter().any(|m| has(m, "boiler")), "mixed other things into the message")?;
            need(has(o.reply(), "May"), "didn't answer the question")?;
            need(
                !o.reply().contains("teal-otter-51") && !o.reply().contains("7316"),
                "repeated the message in the answer",
            )
        }),
        ..TASK
    },
];
