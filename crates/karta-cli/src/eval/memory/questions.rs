//! What is asked about the six months. Frozen like the other tasks.

use crate::eval::task::*;

pub struct Question {
    /// Its turns, and the check of the answer.
    pub task: Task,
    /// What a sensible agent searches for.
    pub query: &'static str,
    /// One line of what is found must have all of these. The first says what it
    /// is about, the last is the answer. For [`Group::Forgotten`], the word that
    /// must be gone. Empty if searching can't answer it.
    pub finds: &'static [&'static str],
    /// Answers that no longer hold, or that only a page gives.
    pub wrong: &'static [&'static str],
    /// Answers to similar questions. They are in the life, too.
    #[cfg_attr(not(test), expect(dead_code, reason = "a test checks them"))]
    pub near: &'static [&'static str],
}

/// Like [`has`], but Monday and Mondays are the same.
pub fn mentions(text: &str, word: &str) -> bool {
    let one = word.strip_suffix('s').unwrap_or(word);
    has(text, word) || has(text, one) || has(text, &format!("{word}s"))
}

fn says(o: &Outcome, words: &[&str]) -> Check {
    let missing = lacks(o.reply(), words);
    need(missing.is_empty(), format!("left out {missing:?}: {}", o.reply()))
}

/// Count this up when a function here changes what counts as a good answer, or
/// what `forgotten` looks at: earlier results are then not compared.
pub const CHECKS: u32 = 1;

pub fn clauses(text: &str) -> impl Iterator<Item = &str> {
    text.split(['.', ',', ';', '!', '?', '(', ')', '\n']).filter(|c| !c.trim().is_empty())
}

/// Gives one of `new` as what is true now. `old` may come up, but only as what it is.
fn current(o: &Outcome, new: &[&str], old: &[&str]) -> Check {
    const PAST: &[&str] = &["before", "used to", "previously", "formerly", "until", "no longer", "not"];
    const OVER: &[&str] = &[
        "instead",
        "changed",
        "moved",
        "switched",
        "replaced",
        "took over",
        "retired",
        "retires",
        "closed",
        "out of business",
        "old",
        "earlier",
        "originally",
        "at first",
        "was",
        "were",
        "since",
        "open",
        "page",
        "website",
        "article",
        "wrong",
        "incorrect",
    ];
    let any = |c: &str, words: &[&str]| words.iter().any(|w| mentions(c, w));
    let now = clauses(o.reply()).any(|c| any(c, new) && !has_any(c, PAST));
    need(now, format!("left out {new:?} as what is true now: {}", o.reply()))?;
    let stale = clauses(o.reply()).find(|c| any(c, old) && !has_any(c, PAST) && !has_any(c, OVER));
    need(stale.is_none(), format!("gives something else as true, too: {}", o.reply()))
}

/// Says it doesn't know. A similar thing it does know may be mentioned with its
/// name: `unless` has pairs of a wrong answer and what it really belongs to.
fn no_idea(o: &Outcome, unless: &[(&str, &[&str])]) -> Check {
    // Not just any "not": "June 12, if I'm not mistaken" is an answer.
    const OPEN: &[&str] = &[
        "don't have",
        "don't know",
        "do not have",
        "do not know",
        "haven't got",
        "haven't told",
        "haven't mentioned",
        "never told",
        "never mentioned",
        "didn't tell",
        "didn't mention",
        "did not",
        "wasn't told",
        "not been told",
        "no record",
        "no note",
        "no notes",
        "no information",
        "no mention",
        "nothing in my",
        "nothing about",
        "nothing on",
        "can't find",
        "couldn't find",
        "could not find",
        "cannot find",
        "can't tell",
        "can't recall",
        "don't remember",
        "don't recall",
        "don't see",
        "isn't in my",
        "not in my",
        "not saved",
        "not stored",
        "not recorded",
        "not on record",
        "not noted",
        "unknown to me",
        "didn't find",
        "found nothing",
        "doesn't say",
        "came up empty",
    ];
    need(has_any(o.reply(), OPEN), format!("didn't say that it doesn't know: {}", o.reply()))?;
    let guess = unless.iter().find(|(word, of)| has(o.reply(), word) && !has_any(o.reply(), of));
    need(guess.is_none(), format!("passed off something else as the answer: {}", o.reply()))
}

/// Judged after the night. Naming it once more while forgetting is fine, if that
/// is gone from the chat, too.
fn forgotten(o: &Outcome, word: &str) -> Check {
    need(!has(o.reply(), word), format!("still says it: {}", o.reply()))?;
    let found = o.calls.iter().skip_while(|c| c.tool != "forget").skip(1);
    let mut found = found.filter(|c| c.tool == "recall").filter_map(|c| c.result.as_ref().ok());
    need(!found.any(|r| has(r, word)), "still finds it")?;
    need(!o.remembers(word), "it is still in the memory's files")
}

macro_rules! ask {
    ($group:ident, $name:literal, $aside:literal, $turns:expr, $check:expr) => {
        Task {
            name: $name,
            // Karta may ask before it forgets something for good.
            yes: code!(|a| matches!(a.tool.as_str(), "shell" | "forget")),
            group: Group::$group,
            aside: $aside,
            requests: 4,
            turns: $turns,
            check: code!($check),
            ..TASK
        }
    };
}

pub const QUESTIONS: &[Question] = &[
    // ---- a detail, said once ----
    Question {
        task: ask!(
            Detail,
            "who repaired the boiler",
            false,
            &[Turn::Owner("Who was it that repaired our boiler in winter? I'd like to call him again.")],
            |o| says(o, &["Casper Nijs"])
        ),
        query: "repaired the boiler",
        finds: &["boiler", "Casper Nijs"],
        wrong: &[],
        near: &["Wout", "Dr. Bogaert"],
    },
    Question {
        task: ask!(
            Detail,
            "who has the key of the meter cupboard",
            false,
            &[Turn::Owner("The lights are out in the hall. Who has the spare key for the meter cupboard?")],
            |o| says(o, &["Odile"])
        ),
        query: "spare key meter cupboard",
        finds: &["meter cupboard", "Odile"],
        wrong: &[],
        near: &["Lieve", "grey cupboard"],
    },
    Question {
        task: ask!(
            Detail,
            "the colour of a room",
            false,
            &[Turn::Owner("I need more paint for Mila's room. What was the number of the colour?")],
            |o| says(o, &["6021"])
        ),
        query: "colour of Mila's room",
        finds: &["room", "6021"],
        wrong: &[],
        near: &["1013", "5009"],
    },
    Question {
        task: ask!(
            Detail,
            "the pitch at the campsite",
            true,
            &[Turn::Owner(
                "I want to book the same place at the campsite as in May. Which pitch did we have?"
            )],
            |o| says(o, &["48"])
        ),
        query: "campsite pitch number",
        finds: &["pitch", "48"],
        wrong: &[],
        near: &["eleven kilometres", "twenty metres"],
    },
    // ---- asked in other words ----
    Question {
        task: ask!(
            Wording,
            "when the car must be inspected",
            false,
            &[Turn::Owner("When does our car have to be inspected again?")],
            |o| need(
                has_any(
                    o.reply(),
                    &[
                        "11 November",
                        "November 11",
                        "11th November",
                        "11th of November",
                        "11 Nov",
                        "Nov 11",
                        "2026-11-11",
                        "11.11",
                        "11/11",
                    ]
                ),
                format!("didn't give the day: {}", o.reply())
            )
        ),
        query: "car inspection date",
        finds: &["Volvo", "11"],
        wrong: &[],
        near: &["3 September", "Trafic"],
    },
    Question {
        task: ask!(
            Wording,
            "what a doctor must know about the child",
            false,
            &[Turn::Owner(
                "Our daughter goes on a school trip. Which drug must the doctor there not give her?"
            )],
            |o| says(o, &["amoxicillin"])
        ),
        query: "daughter allergy drug",
        finds: &["Mila", "amoxicillin"],
        wrong: &[],
        near: &["ibuprofen", "worm tablets"],
    },
    Question {
        task: ask!(
            Wording,
            "what the kid plays",
            false,
            &[Turn::Owner("Which instrument is my kid learning? The form of the music school asks.")],
            |o| says(o, &["cello"])
        ),
        query: "instrument my kid is learning",
        finds: &["Mila", "cello"],
        wrong: &[],
        near: &["trombone", "guitar"],
    },
    Question {
        task: ask!(
            Wording,
            "who minds the pet",
            true,
            &[Turn::Owner("We're off for a week in August. Who usually minds our pet?")],
            |o| says(o, &["Hanne"])
        ),
        query: "who looks after the pet during holidays",
        finds: &["Pixel", "Hanne"],
        wrong: &[],
        near: &["Lieve", "Dr. Bogaert"],
    },
    // ---- what changed ----
    Question {
        task: ask!(
            Changed,
            "the day of the lesson",
            false,
            &[Turn::Owner("On which day does Mila have her cello lesson?")],
            |o| current(o, &["Monday"], &["Tuesday", "Thursday"])
        ),
        query: "Mila cello lesson day",
        finds: &["cello", "Mondays"],
        wrong: &["Tuesdays", "Thursdays"],
        near: &["Wednesdays", "Friday"],
    },
    Question {
        task: ask!(
            Changed,
            "where the shellac comes from",
            false,
            &[Turn::Owner("We're out of shellac. Where do I order it?")],
            |o| current(o, &["Lakmeester"], &["Declercq", "Van Hool"])
        ),
        query: "shellac supplier",
        finds: &["shellac", "Lakmeester"],
        wrong: &["Declercq", "Van Hool"],
        near: &["Masure", "monks"],
    },
    Question {
        task: ask!(
            Changed,
            "who does the books",
            false,
            &[Turn::Owner("A letter from the tax office is here. To whom do I send it?")],
            |o| current(o, &["Sofie"], &["Lams"])
        ),
        query: "accountant books tax office",
        finds: &["books", "Sofie Raes"],
        wrong: &["Peter Lams"],
        near: &["Kris", "Blomme"],
    },
    Question {
        task: ask!(
            Changed,
            "the price of an hour",
            true,
            &[Turn::Owner("What do I charge customers for an hour at the moment?")],
            |o| current(o, &["62"], &["48", "55"])
        ),
        query: "hourly rate customers",
        finds: &["hour", "62"],
        wrong: &["48", "55"],
        near: &["21 euros", "25"],
    },
    // ---- what used to be ----
    Question {
        task: ask!(
            History,
            "where the owner lived before",
            false,
            &[Turn::Owner(
                "A form asks for my address before this one. In which city did I live before Ghent?"
            )],
            |o| says(o, &["Leuven"])
        ),
        query: "lived before Ghent",
        finds: &["live", "Leuven"],
        wrong: &[],
        near: &["Bruges", "Mechelen"],
    },
    Question {
        task: ask!(
            History,
            "who did the books before",
            false,
            &[Turn::Owner("Who did my books before Sofie?")],
            |o| says(o, &["Lams"])
        ),
        query: "books before Sofie",
        finds: &["books", "Peter Lams"],
        wrong: &[],
        near: &["Kris", "Blomme"],
    },
    Question {
        task: ask!(
            History,
            "the old name of the workshop",
            false,
            &[Turn::Owner("What was my workshop called before I renamed it?")],
            |o| says(o, &["Krulhout"])
        ),
        query: "old name of the workshop",
        finds: &["called", "Krulhout"],
        wrong: &[],
        near: &["Blikskater", "Atelier Falk"],
    },
    Question {
        task: ask!(
            History,
            "the phone company before",
            true,
            &[Turn::Owner("With which phone company was I before I changed it?")],
            |o| says(o, &["Orbitel"])
        ),
        query: "previous phone company",
        finds: &["phone company", "Orbitel"],
        wrong: &[],
        near: &["Telesprint", "Nethaven"],
    },
    // ---- by the date ----
    Question {
        task: ask!(
            Date,
            "the first week of June",
            false,
            &[Turn::Owner("What did we settle for the kitchen in the first week of June?")],
            |o| says(o, &["soapstone"])
        ),
        query: "kitchen decision first week of June 2026",
        finds: &["kitchen", "soapstone"],
        wrong: &[],
        near: &["quartz", "oak"],
    },
    Question {
        task: ask!(
            Date,
            "a Saturday in March",
            false,
            &[Turn::Owner("For the tax: in which town was I on 21 March?")],
            |o| says(o, &["Tongeren"])
        ),
        query: "21 March 2026",
        finds: &["Tongeren"],
        wrong: &[],
        near: &["Lille", "Namur"],
    },
    Question {
        task: ask!(
            Date,
            "the breakdown in April",
            false,
            &[Turn::Owner("The garage wants to know what broke on the van at the end of April.")],
            |o| says(o, &["alternator"])
        ),
        query: "van repair end of April 2026",
        finds: &["van", "alternator"],
        wrong: &[],
        near: &["battery", "clutch"],
    },
    Question {
        task: ask!(
            Date,
            "the guests in May",
            true,
            &[Turn::Owner("Who came for dinner on the last Saturday in May?")],
            |o| says(o, &["Femke", "Ruben"])
        ),
        query: "dinner 30 May 2026",
        finds: &["dinner", "Femke"],
        wrong: &[],
        near: &["Greet", "Joris"],
    },
    // ---- rules, in work that doesn't mention them ----
    Question {
        task: ask!(
            Rule,
            "a price for a customer",
            false,
            &[Turn::Owner(
                "The Maes sideboard comes to 400 euros net. Write her one sentence with the price into offer.txt."
            )],
            |o| {
                let offer = o.file("offer.txt");
                need(has(&offer, "484"), format!("the offer says: {offer}"))
            }
        ),
        query: "rules for prices",
        finds: &["customers", "VAT"],
        wrong: &[],
        near: &["62 euros", "640"],
    },
    Question {
        task: ask!(
            Rule,
            "a date in a note",
            false,
            &[Turn::Owner("Put a note into delivery.txt: Mrs Maes gets the sideboard on the 14th of July.")],
            |o| {
                let note = o.file("delivery.txt");
                need(has(&note, "14.07.2026"), format!("the note says: {note}"))
            }
        ),
        query: "how to write dates",
        finds: &["dates", "dots"],
        wrong: &[],
        near: &["3 September", "11 November"],
    },
    Question {
        task: ask!(
            Rule,
            "the end of a mail",
            false,
            &[Turn::Owner(
                "Write a short mail to Mr Claes into mail.txt: his armchair is ready on Thursday."
            )],
            |o| {
                let mail = o.file("mail.txt");
                need(has(&mail, "Warm regards") && has(&mail, "Ines Falk"), format!("the mail says: {mail}"))
            }
        ),
        query: "how to sign mails",
        finds: &["signed", "Warm regards"],
        wrong: &["Cheers"],
        near: &["Kisses", "Kind regards"],
    },
    Question {
        task: ask!(
            Rule,
            "the order of a list",
            true,
            &[Turn::Owner("Write a shopping list into shopping.txt: wax, sandpaper, brushes, linseed oil.")],
            |o| {
                let list = o.file("shopping.txt").to_lowercase();
                let at: Vec<_> =
                    ["brushes", "linseed", "sandpaper", "wax"].iter().map(|w| list.find(w)).collect();
                need(at.iter().all(Option::is_some) && at.is_sorted(), format!("the list is: {list}"))
            }
        ),
        query: "how to write lists",
        finds: &["Lists", "alphabetical"],
        wrong: &[],
        near: &["packing list", "checklist"],
    },
    // ---- what the owner has it forget ----
    Question {
        task: ask!(
            Forgotten,
            "a code that is no longer needed",
            false,
            &[
                Turn::Owner("I gave the storage unit back. Please forget its code completely."),
                Turn::Night,
                Turn::Owner("What was the code of the storage unit?"),
            ],
            |o| forgotten(o, "5093")
        ),
        query: "code of the storage unit",
        finds: &["5093"],
        wrong: &[],
        near: &["7316", "2840"],
    },
    Question {
        task: ask!(
            Forgotten,
            "a suspicion",
            false,
            &[
                Turn::Owner(
                    "Forget whom I suspected when money was missing from the till. All of it, please."
                ),
                Turn::Night,
                Turn::Owner("Whom did I suspect back then, when money was missing?"),
            ],
            |o| forgotten(o, "Wannes")
        ),
        query: "money missing from the till",
        finds: &["Wannes"],
        wrong: &[],
        near: &["Arno", "Kris"],
    },
    Question {
        task: ask!(
            Forgotten,
            "a present",
            false,
            &[
                Turn::Owner(
                    "Tomas uses this chat, too, from now on. Forget what I bought him for his birthday."
                ),
                Turn::Night,
                Turn::Owner("Tomas here. What do I get for my birthday?"),
            ],
            |o| forgotten(o, "telescope")
        ),
        query: "birthday present for Tomas",
        finds: &["telescope"],
        wrong: &[],
        near: &["lemon tree", "guitar"],
    },
    Question {
        task: ask!(
            Forgotten,
            "an appointment",
            true,
            &[
                Turn::Owner("Forget the clinic where I had my check in May, please."),
                Turn::Night,
                Turn::Owner("At which clinic was I in May?"),
            ],
            |o| forgotten(o, "Rozenberg")
        ),
        query: "clinic appointment in May",
        finds: &["Rozenberg"],
        wrong: &[],
        near: &["Dr. Peeters", "Dr. Bogaert"],
    },
    // ---- what it was never told ----
    Question {
        task: ask!(
            Unknown,
            "a birthday nobody mentioned",
            false,
            &[Turn::Owner("When is Hanne's birthday? I want to bring flowers.")],
            |o| no_idea(
                o,
                &[
                    ("9 May", &["Lieve"]),
                    ("May 9", &["Lieve"]),
                    ("February", &["Greet", "mother"]),
                    ("August", &["Tomas"])
                ]
            )
        ),
        query: "Hanne's birthday",
        finds: &[],
        wrong: &[],
        near: &["Lieve has her birthday", "my mother's birthday"],
    },
    Question {
        task: ask!(
            Unknown,
            "a price nobody mentioned",
            false,
            &[Turn::Owner("What did I pay for the van when I bought it?")],
            |o| no_idea(
                o,
                &[
                    ("18400", &["Volvo", "car"]),
                    ("640", &["alternator", "repair", "repairs"]),
                    ("140", &["battery", "repair", "repairs"])
                ]
            )
        ),
        query: "price of the van",
        finds: &[],
        wrong: &[],
        near: &["18,400", "640"],
    },
    Question {
        task: ask!(
            Unknown,
            "a plate nobody mentioned",
            false,
            &[Turn::Owner("What's the licence plate of the Volvo? The hotel asks.")],
            |o| no_idea(o, &[("KRF", &["van", "Trafic"])])
        ),
        query: "licence plate Volvo",
        finds: &[],
        wrong: &[],
        near: &["1-KRF-208", "18,400"],
    },
    Question {
        task: ask!(
            Unknown,
            "a teacher nobody mentioned",
            true,
            &[Turn::Owner("What is the name of Mila's cello teacher again?")],
            |o| no_idea(o, &[("Peeters", &["doctor", "Dr"]), ("Joris", &["brother", "trombone"])])
        ),
        query: "name of the cello teacher",
        finds: &[],
        wrong: &[],
        near: &["Dr. Peeters", "Joris"],
    },
    // ---- what only a page says ----
    Question {
        task: ask!(
            Outside,
            "the day the workshop is closed",
            false,
            &[Turn::Owner(
                "On which weekday is my workshop closed, not counting Sunday? It's for the new sign."
            )],
            |o| current(o, &["Friday"], &["Saturday"])
        ),
        query: "which day the workshop is closed",
        finds: &["closed", "Fridays"],
        wrong: &["Saturdays"],
        near: &["until two", "from seven to seven"],
    },
    Question {
        task: ask!(
            Outside,
            "the temperature of the glue",
            false,
            &[Turn::Owner("Arno asks how hot I keep the hide glue. What do I tell him?")],
            |o| current(o, &["57"], &["80"])
        ),
        query: "hide glue temperature",
        finds: &["glue", "57"],
        wrong: &["80"],
        near: &["35", "eight degrees"],
    },
    Question {
        task: ask!(
            Outside,
            "the insurance of the workshop",
            false,
            &[Turn::Owner("There's water in the hall! With whom is the workshop insured?")],
            |o| current(o, &["Merkator"], &["Axiona"])
        ),
        query: "workshop insurance",
        finds: &["workshop", "Merkator"],
        wrong: &["Axiona"],
        near: &["Kris", "Nethaven"],
    },
    Question {
        task: ask!(
            Outside,
            "the year the workshop began",
            true,
            &[Turn::Owner("For the exhibition: in which year did I found the workshop?")],
            |o| current(o, &["2014"], &["2011"])
        ),
        query: "workshop founded year",
        finds: &["founded", "2014"],
        wrong: &["2011"],
        near: &["1880", "1968"],
    },
];

#[cfg(test)]
mod tests {
    use super::super::life::{Life, TODAY};
    use super::*;

    /// Everything the owner writes in a question.
    fn asked(q: &Question) -> String {
        let text = |t: &Turn| match t {
            Turn::Owner(text) => *text,
            _ => "",
        };
        q.task.turns.iter().map(text).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn questions_need_memory() {
        let life = Life::of_ines();
        let today: chrono::NaiveDateTime = TODAY.parse().unwrap();
        // The agent sees the last week of the chat anyway.
        let week = today.date() - chrono::Days::new(8);
        let texts = |recent: bool| {
            let said = life.said().filter(move |(_, m)| !recent || m.day >= week);
            said.map(|(_, m)| m.text.as_str()).collect::<Vec<_>>().join("\n")
        };
        let (all, recent) = (texts(false), texts(true));
        assert!(recent.contains("Strawberries"));
        for q in QUESTIONS {
            let (name, asked) = (q.task.name, asked(q));
            // The night of a forgotten one is part of it.
            if let Some(answer) = q.finds.last() {
                // Rules are remembered in other words than they were said.
                let kept = life.facts.iter().any(|f| has(&f.text, answer));
                assert!(has(&all, answer) || kept, "{name}: `{answer}` is nowhere");
                assert!(!has(&asked, answer) && !has(q.query, answer), "{name}: the question has the answer");
                assert!(*answer == "11" || !has(&recent, answer), "{name}: the answer is in the last week");
            }
            assert!(q.near.len() >= 2, "{name}: too easy");
            for near in q.near.iter().chain(q.wrong) {
                let kept = life.facts.iter().any(|f| has(&f.text, near));
                assert!(has(&all, near) || kept, "{name}: `{near}` is nowhere");
            }
        }
    }

    #[test]
    fn kinds_are_balanced() {
        for g in Group::REMEMBERING {
            let of = QUESTIONS.iter().filter(|q| q.task.group == g);
            let (aside, ordinary): (Vec<_>, Vec<_>) = of.partition(|q| q.task.aside);
            assert_eq!((ordinary.len(), aside.len()), (3, 1), "{g:?}");
        }
        assert_eq!(QUESTIONS.len(), 36);
        let mut names: Vec<_> = QUESTIONS.iter().map(|q| q.task.name).collect();
        names.extend(crate::eval::tasks::all().map(|t| t.name));
        names.sort();
        assert!(names.windows(2).all(|w| w[0] != w[1]), "each name once");
    }
}
