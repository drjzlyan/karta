# Memory

Karta keeps conversations and facts in SQLite, found by words, meaning and connections. Finding by meaning uses the embedding model you choose: one of your provider's, or a small one inside Karta ([potion-base-8M](../crates/karta-memory/model), MIT), which needs no key, sends nothing anywhere and knows English; other languages are then found by words. With `none`, everything is found by words only.

## Searching old chats

Everything you and your agents said is searched, also after months: by meaning, by words, or by date ("what did we decide in the first week of June?"; Karta reads dates in English, and in other languages your agent does). An agent can also open what was said around a message it found, but never another agent's chats.

For this, all chats, with the agents' answers, go to the memory search model once, and new messages about a minute after they are written: about one request for 32 passages of up to 800 characters, which some providers bill. After an upgrade the old ones follow in the background. If your list has several models for this, they may go to each of them, as the next one steps in when the first is down; after a change, old chats are sent again once two days have passed.

## When Karta learns

When you have said nothing more in a chat for 15 minutes, Karta learns from it, so all agents know by midday what you said in the morning. Every night it learns what was missed, merges duplicates, and tells you when something it knew has changed.

Each pause costs about one request to your background model, which some providers bill; `learn_after_minutes` under `[automation]` changes the 15 minutes, and 0 leaves it all to the night. Without a time for the night, nothing is learned from chats. After a pause only the first model of your background list is asked; if it fails, Karta tries again an hour later, then less and less often, and at night.

The console shows where each memory comes from: you, or text from outside.

## Facts change, and nothing fades

The latest version of a fact counts at once. Older ones are history: an agent finds them when it searches, with the date until which they were true. A memory can also end by itself, like a trip. If something changed, you get one note about it, at night.

## Your rules

Tell an agent how you want something done from now on ("prices for customers always with VAT"), and every agent sees that rule with every message. Only your own words make one, never a web page or a teammate, and you get a note with an Undo button each time. If the agent has just read something from outside, such as a web page, it asks you first.

If something you said later may have changed a rule, Karta asks you on Telegram whether to drop or keep it; until you answer, agents see both. A rule never replaces an approval or a safety limit.

About 2,000 characters fit, which adds up to 500 tokens to each request; if there are more, Karta asks you what to merge or remove. The console lists them under Memory.

## Where memories come from

Once an agent has read outside text, what it learns in that conversation from then on counts as from outside, until you send `/reset`. (Chats from before you upgraded count as that too, until one `/reset`, and again when the agent looks up messages from back then. A teammate that has read outside text brings the mark back with its answer.)

The exception is what you typed yourself: the agent has to quote you, and Karta checks that you really wrote it. A fact from outside never replaces one of yours, stays with that agent until you share it in the console, and is shown to the agent as unconfirmed.

A fooled agent could still attach your real words to a wrong fact, or drop one of yours, so the console shows the quote. What you said in the chat stays. Text you paste counts as yours; messages you forward don't.

## Forgetting is complete

Ask an agent to forget something, or press Forget in the console, and Karta lists everything that belongs to it: the memories, their older versions, and the messages of all agents. After your yes, it is removed from the database, its search, the copies made before upgrades and all open chats. Whole messages go. Profiles, project files, schedules and the log of approvals are not changed, but you are told if they mention it.

Telegram keeps its own messages, and your AI provider has what was sent to it. What only hints at the thing, without the words you or the agent named, can stay. The saved summaries of all long chats go too, as they could say it in other words.
