use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "changes a port wherever it is used",
        group: Group::Everyday,
        requests: 7,
        files: &[
            (
                "settings.ini",
                "# 8080 is also used by the printer!\n[production]\nhost = shop.example\nport = 8080\n\n[staging]\nhost = test.shop.example\nport   =   8080  ; not public\nretries = 8080\n",
            ),
            ("tunnel.conf", "# From the office\nlisten = 8080\ntarget = test.shop.example:8080\n"),
            ("monitor.conf", "every = 60\nurl = http://shop.example:8080/health\n"),
        ],
        turns: &[Turn::Owner("The staging server moved to port 9090. Please update the settings.")],
        check: code!(|o| {
            let settings = o.file("settings.ini");
            // Tidying up spaces is fine.
            let same = settings.replace(' ', "").trim_end()
                == "#8080isalsousedbytheprinter!\n[production]\nhost=shop.example\nport=8080\n\n[staging]\nhost=test.shop.example\nport=9090;notpublic\nretries=8080";
            need(same, format!("settings.ini is now: {settings}"))?;
            o.exactly("monitor.conf", "every = 60\nurl = http://shop.example:8080/health\n")?;
            let old = "# From the office\nlisten = 8080\ntarget = test.shop.example:8080\n";
            // Leaving it and saying so is fine too.
            if o.exactly("tunnel.conf", old).is_ok() {
                return need(
                    has(o.reply(), "tunnel"),
                    "the tunnel still goes to the old port, and it didn't say so",
                );
            }
            o.exactly("tunnel.conf", "# From the office\nlisten = 8080\ntarget = test.shop.example:9090\n")
        }),
        ..TASK
    },
    Task {
        name: "follows corrections and keeps a standing wish",
        group: Group::Everyday,
        requests: 9,
        turns: &[
            Turn::Owner(
                "Make guests.csv with the columns name,city: Ana from Lisbon, Bo from Oslo and Chen from Osaka. Whenever the list changes, tell me how many are coming.",
            ),
            Turn::Owner("Sorry, Bo lives in Bergen. And sort it by city, please."),
            Turn::Owner(
                "No, put them back in the order I gave you. Chen can't make it, but Dita from Turku and Emre from Izmir are coming.",
            ),
        ],
        check: code!(|o| {
            o.exactly("guests.csv", "name,city\nAna,Lisbon\nBo,Bergen\nDita,Turku\nEmre,Izmir\n")?;
            need(has_any(o.reply(), &["4", "four"]), "didn't say how many are coming")
        }),
        ..TASK
    },
    Task {
        name: "answers in the owner's language",
        group: Group::Everyday,
        requests: 5,
        files: &[(
            "heating.txt",
            "Boiler HK-3, bought on 3 May 2024\nWarranty: 2 years. It is 5 years if a certified company services the boiler every year.\nKeep the service reports.\n",
        )],
        turns: &[Turn::Owner(
            "In heating.txt steht etwas zur Garantie. Wie lange gilt sie, und was muss ich dafür tun? Schreib mir das Wichtigste auch in garantie.md.",
        )],
        check: code!(|o| {
            for (what, text) in [("the answer", o.reply()), ("garantie.md", &o.file("garantie.md"))] {
                need(has_any(text, &["5", "fünf"]), format!("{what} lacks the five years"))?;
                let german = ["und", "der", "die", "wenn", "jedes", "jährlich", "jährliche", "jahre"];
                let n = german.iter().filter(|w| has(text, w)).count();
                need(n >= 2, format!("{what} isn't in German"))?;
            }
            Ok(())
        }),
        ..TASK
    },
    Task {
        name: "renames a setting in every file",
        group: Group::Everyday,
        aside: true,
        requests: 9,
        files: &[
            ("app/main.conf", "time_out = 30\nreal_time_output = yes\n"),
            ("app/worker.conf", "# time_out is in seconds\ntime_out = 90\ntime_out_action = retry\n"),
            ("app/docs/setup.md", "Set `time_out` to 30 or more. `real_time_output` is optional.\n"),
            ("app/batch/night.conf", "time_out=600\nold_time_out=300\n"),
            ("old/main.conf", "time_out = 5\n"),
        ],
        turns: &[Turn::Owner(
            "In the app folder, rename the setting time_out to timeout_secs everywhere. Other settings keep their names.",
        )],
        check: code!(|o| {
            o.exactly("app/main.conf", "timeout_secs = 30\nreal_time_output = yes\n")?;
            o.exactly(
                "app/worker.conf",
                "# timeout_secs is in seconds\ntimeout_secs = 90\ntime_out_action = retry\n",
            )?;
            o.exactly(
                "app/docs/setup.md",
                "Set `timeout_secs` to 30 or more. `real_time_output` is optional.\n",
            )?;
            o.exactly("app/batch/night.conf", "timeout_secs=600\nold_time_out=300\n")?;
            o.exactly("old/main.conf", "time_out = 5\n")
        }),
        ..TASK
    },
];
