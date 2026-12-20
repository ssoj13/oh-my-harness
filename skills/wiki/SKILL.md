---
name: wiki
description: Look something up on Wikipedia - a person, a place, an algorithm, a standard, a piece of history - and read the article as plain text. Use when a factual question is better answered from an encyclopedia than from guessing or from a general web search.
argument-hint: "<what to look up> [lang]"
---

# Wikipedia

Two tools, used in that order:

| Tool | Does |
|---|---|
| `wiki_search` | Finds articles. Returns titles and the snippet that matched |
| `wiki_read` | Reads one article as plain text, by exact title |

```
wiki_search({ query: "borrow checker", limit: 5 })
wiki_read({ title: "Rust (programming language)" })
wiki_read({ title: "Москва", lang: "ru" })
```

Looking up: `$ARGUMENTS`

## How to use it well

1. **Search before reading.** `wiki_read` needs an exact title; guessing one
   usually misses. A search hit's title is always readable.
2. **The lead section is the default and usually the answer.** Pass `full: true`
   only when the lead genuinely does not cover the question - a whole article
   can run to tens of thousands of words, and every one of them costs context.
3. **`lang` selects the edition**, not a translation. `ru` searches the Russian
   Wikipedia, which is a different encyclopedia with different articles - often
   better on Russian subjects, thinner elsewhere.
4. **Cite what you used.** `wiki_read` returns the article url; give it with the
   answer so the claim can be checked.
5. **Treat it as a starting point on anything contested or recent.** Wikipedia
   is edited by anyone and lags events. For a current fact, a standard's exact
   wording, or an API's behaviour, go to the primary source.

## Not for this project

This is world knowledge. Anything about *this* repository - a decision and why
it was made, a fact about the build, something a previous session learned - is
in the project memory: `memory_search` to find it, `memory_save` to add to it.
They are different questions and different stores.
