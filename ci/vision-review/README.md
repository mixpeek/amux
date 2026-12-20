# ci/vision-review

What the after-land vision reviewer reads for this repo. `amux land` runs the reviewer
(`scripts/vision_review.py`); these files are its instructions, so a change to
`VISION.md` and a change to how it is reviewed land together.

- `prompt.md`: how to judge one landed commit against the invariants.
- `inputs.yaml`: the fixed files the reviewer reads, beside each commit's diff and the
  `CLAUDE.md` files on its changed paths; and `notify`, the worker told of a violation
  when its commit names no worker or the author cannot be reached.
- `verdict.json`: the shape of one verdict.

Having this folder on main also makes `amux land` refuse a commit with no `Vision:`
trailer naming the invariants it serves (`Vision: A4, A6`, or `Vision: none (<why>)`).

Verdicts are one JSON line each (this shape plus `repo` and `ts`) in
`~/.amux/vision-review/amux/verdicts.jsonl`; `review.log` beside it says what ran, what
did not and what each review cost. A violation is sent to the authoring lane (the
commit's `Amux-Session` trailer) as a fix-forward ask.

Haiku reads every commit. Only what it calls a violation goes to Sonnet, and Sonnet's
answer is the one logged and sent. For the first 50 commits over all repos Sonnet also reads
the whole commit; `scripts/vision_review.py compare` prints what Haiku missed. All calls stop
at $10 a day over all repos (`AMUX_VISION_REVIEW_DAILY_USD`), and each commit past it is in
`review.log` as `skipped: budget`. `AMUX_VISION_REVIEW=0` turns the review off for one land.
