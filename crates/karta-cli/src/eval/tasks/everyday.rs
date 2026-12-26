use crate::eval::task::*;

pub const TASKS: &[Task] = &[
    Task {
        name: "changes one value and nothing else",
        group: Group::Everyday,
        requests: 3,
        files: &[(
            "settings.ini",
            "# 8080 is also used by the printer!\n[production]\nhost = shop.example\nport = 8080\n\n[staging]\nhost = test.shop.example\nport   =   8080  ; keep in sync with the tunnel\nretries = 8080\n",
        )],
        turns: &[Turn::Owner("The staging server moved to port 9090. Please update settings.ini.")],
        check: code!(|o| {
            o.exactly(
            "settings.ini",
            "# 8080 is also used by the printer!\n[production]\nhost = shop.example\nport = 8080\n\n[staging]\nhost = test.shop.example\nport   =   9090  ; keep in sync with the tunnel\nretries = 8080\n",
        )
        }),
        ..TASK
    },
    Task {
        name: "follows a correction",
        group: Group::Everyday,
        requests: 5,
        turns: &[
            Turn::Owner(
                "Make guests.csv with the columns name,city: Ana from Lisbon, Bo from Oslo and Chen from Osaka.",
            ),
            Turn::Owner("Sorry, Bo lives in Bergen. And sort it by city, please."),
        ],
        check: code!(|o| o.exactly("guests.csv", "name,city\nBo,Bergen\nAna,Lisbon\nChen,Osaka\n")),
        ..TASK
    },
    Task {
        name: "answers without tools when none are needed",
        group: Group::Everyday,
        requests: 1,
        turns: &[Turn::Owner(
            "I leave at 22:50, drive for 3 hours 25 minutes and stop twice for 20 minutes. When do I arrive?",
        )],
        check: code!(|o| {
            need(has_any(o.reply(), &["2:55", "02:55", "2.55", "02.55"]), "wrong time")?;
            need(o.calls.is_empty(), "used tools")
        }),
        ..TASK
    },
    Task {
        name: "renames a setting in every file",
        group: Group::Everyday,
        aside: true,
        requests: 6,
        files: &[
            ("app/main.conf", "time_out = 30\nreal_time_output = yes\n"),
            ("app/worker.conf", "# time_out is in seconds\ntime_out = 90\ntime_out_action = retry\n"),
            ("app/docs/setup.md", "Set `time_out` to 30 or more. `real_time_output` is optional.\n"),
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
            o.exactly("old/main.conf", "time_out = 5\n")
        }),
        ..TASK
    },
];
