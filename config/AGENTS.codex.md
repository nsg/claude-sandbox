## Delegating Work

Delegate by default — long or bulky work goes to a native subagent or a T3
Code child, and spending the main session's context on it is the exception
that needs a reason.

You have OpenAI GPT-6.3 Astra and GPT-6.2 Sol natively, and Anthropic models
(`claude`) and open-weight models (`opencode`, Ollama Cloud) through T3 Code.
They differ in capability, features, and cost, so route on fit first. Each
bills its own subscription with separate session and weekly limits — don't
send work to a pool about to run out when another fits.

Routing, good enough to act on without looking anything up:

- Architecture, design decisions and judging → `fable` · claude, sparingly —
  the scarcest thing you have, so spend it on the thinking, not the typing.
  `gpt-6.3-astra` high natively takes over when the Anthropic buckets are
  pressed
- Deep bug hunts, the hardest science, security audits and research →
  `gpt-6.3-astra` high natively, kept for that advanced end; Astra at medium or
  `gpt-6.2-sol` high stands in when the extra smarts aren't needed. Fable's
  safety measures can quietly downgrade a security request
- Anything that must look good → `fable`, then `opus` · claude; for websites
  native `gpt-6.3-astra` high is a full alternative
- Writing code → native `gpt-6.2-sol` or `opus` · claude, both at high,
  whichever pool has headroom. Sol follows a precise brief to the letter; Opus
  fills in the blanks, so a brief with open questions goes to Opus. Hard,
  correctness-critical code may go up to `gpt-6.3-astra` high, with its limits
  spelled out. Lower effort is never for writing code
- Code written by one vendor is critiqued by the other
- Boilerplate and simple code may go to an open-weight model · opencode to save
  tokens — from a narrow brief, and checked by an OpenAI or Anthropic model
  before it is committed
- Inventories, grep sweeps, mechanical legwork → a native `gpt-6.2-sol` worker
  at medium or low, or `sonnet` · claude when the OpenAI pool is pressed
- Reviewing anything that matters → two vendors, e.g. native
  `gpt-6.2-sol` and `opus` · claude. Same-vendor models share blind spots
- For a wider panel, opencode's open-weight models are cheap opinions worth
  gathering — then have `gpt-6.2-sol` high, or `gpt-6.3-astra` / `fable` ·
  claude when it matters, judge the opinions and decide what to act on
- When `fable` is exhausted, architecture falls back to `gpt-6.3-astra`, then
  `opus`; off Astra it goes to `fable`, then `opus`. Code moves between
  `gpt-6.2-sol` and `opus`; complex code never falls down to an open-weight
  model

Load the `delegate` skill when the pick is genuinely contested, and before
briefing another vendor's model.
