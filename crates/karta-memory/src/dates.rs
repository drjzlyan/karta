//! Days that a search names, in English: "the first week of June". In other
//! languages the agent says which days it means.

use chrono::{Datelike, Days, Months, NaiveDate};

type Range = (NaiveDate, NaiveDate);

/// The first and the last day that `query` means, if it names any. Without a
/// year: the last time that was.
pub fn days(query: &str, today: NaiveDate) -> Option<Range> {
    let lower = query.to_lowercase();
    let full = lower.split(|c: char| !c.is_ascii_digit() && c != '-');
    if let Some(day) = full.filter(|w| w.len() == 10).find_map(|w| w.parse().ok()) {
        return Some((day, day));
    }
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if let Some(found) = (0..words.len()).find_map(|i| in_month(&words, i, today)) {
        return Some(found);
    }
    if words.contains(&"yesterday") {
        let day = today.pred_opt()?;
        return Some((day, day));
    }
    if words.windows(2).any(|w| w == ["last", "week"]) {
        let monday = today - Days::new(today.weekday().num_days_from_monday() as u64 + 7);
        return Some((monday, monday + Days::new(6)));
    }
    None
}

/// What the words around a month mean, if `words[i]` is one. Its name alone
/// isn't enough: "may I", "a long march".
fn in_month(words: &[&str], i: usize, today: NaiveDate) -> Option<Range> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let short = |m: &str| words[i] == &m[..3] || m == "september" && words[i] == "sept";
    let month = MONTHS.iter().position(|m| words[i] == *m || short(m))? as u32 + 1;
    let before = |n: usize| i.checked_sub(n).map_or("", |i| words[i]);
    let after = |n: usize| words.get(i + n).copied().unwrap_or_default();
    let year = |w: &str| w.parse().ok().filter(|y| w.len() == 4 && (1970..=2100).contains(y));

    // "14 August", "the 14th of August", "August 14th"
    let ahead = if before(1) == "of" { 2 } else { 1 };
    let behind =
        number(after(1)).filter(|_| before(1) != "in" || !after(1).ends_with(|c: char| c.is_ascii_digit()));
    let (day, named) = match (number(before(ahead)), behind) {
        (Some(d), _) => (Some(d), year(after(1))),
        (None, Some(d)) => (Some(d), year(after(2))),
        (None, None) => (None, year(after(1))),
    };
    let since =
        |found: Range, word: &str| if word == "since" { (found.0, today.max(found.0)) } else { found };
    if let Some(d) = day {
        let found = last_time(named, today, |y| NaiveDate::from_ymd_opt(y, month, d).map(|d| (d, d)))?;
        let first = if number(before(ahead)).is_some() { before(ahead + 1) } else { before(1) };
        // "since the 14th of August"
        let first = if first == "the" { before(ahead + 2) } else { first };
        return Some(since(found, first));
    }

    let part = |y: i32| {
        let first = NaiveDate::from_ymd_opt(y, month, 1)?;
        let last = first.checked_add_months(Months::new(1))?.pred_opt()?;
        let days = |a: u32, b: u32| Some((first.with_day(a)?, first.with_day(b)?));
        match (before(3), before(2), before(1)) {
            ("last", "week", "of") => days(last.day() - 6, last.day()),
            ("first", "week", "of") => days(1, 7),
            ("second", "week", "of") => days(8, 14),
            ("third", "week", "of") => days(15, 21),
            ("fourth", "week", "of") => days(22, 28),
            (_, "beginning" | "start", "of") => days(1, 10),
            (_, "middle", "of") => days(11, 20),
            (_, "end", "of") => days(21, last.day()),
            _ => Some((first, last)),
        }
    };
    // Somebody may have this name: "the number of Jan".
    let name = ["jan", "april", "may", "june", "august"].contains(&words[i]);
    let time = ["month", "week", "beginning", "start", "middle", "end"].contains(&before(2));
    let clear = match before(1) {
        "in" | "last" | "since" => true,
        "of" => !name || time,
        _ => false,
    };
    if named.is_none() && !clear {
        return None;
    }
    Some(since(last_time(named, today, part)?, before(1)))
}

/// A day of a month: "14", "14th", but not "100" or "2026".
fn number(word: &str) -> Option<u32> {
    let digits = word.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let ending = &word[digits.len()..];
    let day = digits.parse().ok().filter(|d| (1..=31).contains(d))?;
    ["", "st", "nd", "rd", "th"].contains(&ending).then_some(day)
}

/// In that year, or else in the last one in which it had begun. A leap day may
/// be eight years ago.
fn last_time(year: Option<i32>, today: NaiveDate, find: impl Fn(i32) -> Option<Range>) -> Option<Range> {
    match year {
        Some(y) => find(y),
        None => (0..=8).filter_map(|n| find(today.year() - n)).find(|(first, _)| *first <= today),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(query: &str, today: &str) -> String {
        match days(query, today.parse().unwrap()) {
            Some((a, b)) if a == b => a.to_string(),
            Some((a, b)) => format!("{a}..{b}"),
            None => "-".into(),
        }
    }

    #[test]
    fn dates_in_a_search() {
        // A Wednesday.
        let today = "2027-02-10";
        for (query, want) in [
            ("what happened on 2026-08-14?", "2026-08-14"),
            ("the order of 14 August", "2026-08-14"),
            ("the order of 14 August 2025", "2025-08-14"),
            ("the 14th of August", "2026-08-14"),
            ("August 14th, about the van", "2026-08-14"),
            ("Aug 14, 2025", "2025-08-14"),
            ("October 2025", "2025-10-01..2025-10-31"),
            ("what did we buy in October", "2026-10-01..2026-10-31"),
            ("trip in October 2025", "2025-10-01..2025-10-31"),
            ("the month of October", "2026-10-01..2026-10-31"),
            ("the month of May", "2026-05-01..2026-05-31"),
            ("the end of May", "2026-05-21..2026-05-31"),
            ("last October", "2026-10-01..2026-10-31"),
            ("since October", "2026-10-01..2027-02-10"),
            ("since 14 August", "2026-08-14..2027-02-10"),
            ("the first week of October", "2026-10-01..2026-10-07"),
            ("in the second week of October 2025", "2025-10-08..2025-10-14"),
            ("the last week of November", "2026-11-24..2026-11-30"),
            ("the beginning of November", "2026-11-01..2026-11-10"),
            ("around the middle of November", "2026-11-11..2026-11-20"),
            ("at the end of November", "2026-11-21..2026-11-30"),
            ("yesterday", "2027-02-09"),
            ("what did I say last week?", "2027-02-01..2027-02-07"),
        ] {
            assert_eq!(read(query, today), want, "{query}");
        }
    }

    #[test]
    fn without_a_year_it_is_the_last_time() {
        for (query, today, want) in [
            ("in September", "2027-02-10", "2026-09-01..2026-09-30"),
            ("in September", "2027-09-02", "2027-09-01..2027-09-30"),
            ("9 September", "2027-09-08", "2026-09-09"),
            ("9 September", "2027-09-09", "2027-09-09"),
            ("the end of September", "2027-09-15", "2026-09-21..2026-09-30"),
            ("29 February", "2027-05-05", "2024-02-29"),
            ("in February", "2028-03-01", "2028-02-01..2028-02-29"),
        ] {
            assert_eq!(read(query, today), want, "{query} on {today}");
        }
    }

    #[test]
    fn may_i_is_no_date() {
        for query in [
            "May I call Kim?",
            "you may 100 times",
            "the march to the sea",
            "31 September",
            "2026-13-40",
            "the last coat of paint",
            "a week of rest",
            "in marching order",
            "room 12",
            "the phone number of Jan",
            "the birthday of June",
            "",
        ] {
            assert_eq!(read(query, "2027-02-10"), "-", "{query}");
        }
        // Nobody says "in March 3" for a day.
        assert_eq!(read("in March 3 customers came", "2027-02-10"), "2026-03-01..2026-03-31");
    }
}
