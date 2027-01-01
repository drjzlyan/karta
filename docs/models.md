# Providers and models

## AI providers

Karta works with Synthetic, OpenAI, Claude, or any server that speaks OpenAI's chat completions (`kind = "openai-compatible"` and `base_url` in `config.toml`). Change it with `karta onboard provider models` or in the console. You then choose from that provider's models. OpenAI and Claude bill by use, and their web searches cost extra. Claude Opus 5.6 needs 30-day data retention at Anthropic.

## Models

You choose the models, and Karta never picks one by itself. Every task needs a model: until each has one, Karta doesn't start and setup doesn't go on. Setup shows what your provider lists at that moment and asks for one list for all tasks, or one for each: main, small, vision and background.

If the first model in a list doesn't answer, the next one steps in, and Karta tells you; without a second one, nobody steps in.

Memory search needs another kind of model, so it always has its own list: one of the provider's, `built-in` or `none`. If the provider lists none for this (Synthetic doesn't, for example), you can type an id.

Change your choice with `karta onboard models` or in the console; the console shows the first model of each list, the others are under `[models.backup]` in `config.toml`.

On Synthetic, `infinite:` models don't count against the plan but need one that has them. Memory search changes its model only at the start or at night, because then all memories are indexed again.

## Quota

When under a quarter of your plan is left, background work pauses so your messages go first.
