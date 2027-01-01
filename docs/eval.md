# Testing how well agents work

`karta eval` gives an agent the same everyday tasks, three times each, and checks what it did. The web, its teammates and you are played by stand-ins, so nothing real is touched. The model is real, so it uses your plan, which your agents share.

```sh
karta eval --save before.json
karta eval --against before.json   # after a change
karta eval --only "is brief on the phone" --runs 10
```

- Models answer differently each time: the same prompts passed 79 and then 72 of 81 runs. One comparison shows a big change, not a small one.
- The checks look for certain words and files, so a good answer in unusual words can fail. Read the failed runs in the saved file before you believe a number.
- Some tasks need the sandbox and are skipped without one. Others are only run with `--set-aside`, so that nobody fits the prompts to them.

## Memory

`karta eval --memory` lets your background model learn from six months of chats with an owner who doesn't exist, after each pause and every night, and then asks an agent about them: details, changes, dates, rules, things it was asked to forget and things it was never told. Each run learns everything anew. Your own memory isn't touched, but the learning can take a while, and only some plans don't count it.
