# Issue tracker

## Ticket format

Use this format for Super Board tickets. Keep one card small enough for one PR.

````markdown
## Problem
Describe the missing or broken behavior from the user's side.

## Context
- **Where:** <page or route>
  - a. <step>
  - b. <step>
- **Who:** <who sees it>

## Fix
Describe the intended change in one to three lines.

## Acceptance Criteria
- [ ] <checkable outcome>
- [ ] <checkable outcome>

## Risk
🟢 **Low** · <reason>

## Blocked by
- None.
````

- **Title:** Use `<emoji> [<kind>] <scope>: <what>` in up to 70 characters. Leave out the ticket number.
- **Evidence:** Add an `## Evidence` section for bugs. Where relevant, embed a screenshot and give one reproduction step per line.
- **Acceptance criteria:** Give two to five observable outcomes.
- **Risk and dependencies:** Mark risk low, medium, or high. If blocked, replace `None.` with one `- #N — <why>` bullet per dependency.
- **Human gates:** Mark board tickets that touch money, authentication, or destructive schema changes. If a PR needs a human-only step, record it as `needs-you: <command>` in its body.
