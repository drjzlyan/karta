---
name: writing-skills
description: When and how to save a reusable skill with save_skill after you worked something out. Read this before calling save_skill.
---
# Writing a skill

Save a skill when a task took several attempts, or the owner corrected you, and it is likely to come up again. Don't save one-off facts (use `remember`) or things you already do well.

- `name`: short, lowercase, with dashes.
- `description`: one sentence saying what it does **and when to use it**. It's the only part you see before opening the skill, so put the trigger words in it.
- `instructions`: the steps that worked, exact commands, and the mistakes to avoid. Leave out the story of how you got there. Aim for under 100 lines.
- Put long scripts in `files` (e.g. `scripts/check.sh`) and refer to them. Skills are readable from the shell at the folder `use_skill` prints.
- Never put a key or password in a skill; name the handle (`secret://github`).

Improve an existing skill instead of adding a second one that overlaps. The owner approves every save.
