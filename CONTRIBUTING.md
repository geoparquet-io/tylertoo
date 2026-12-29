# Contributing to tylertoo

Thanks for contributing to tylertoo! Please also make sure to read our [AI policy](#aillm-tool-policy) and [code of conduct](https://github.com/geoparquet-io/tylertoo/blob/main/CODE_OF_CONDUCT.md). The [development guide](https://github.com/geoparquet-io/tylertoo/blob/main/DEVELOPMENT.md) covers setup, tests, and CI checks.

## Getting started

tylertoo aims to be a welcoming, inclusive community. New contributions are great! Here are some things to keep in mind for first-timers.

### Proposing changes

Small changes like bug fixes are generally accepted provided they pass CI and adversarial review, and a human maintainer has signed off on them. (Maintainers may self-merge.)

Substantive design discussions happen in GitHub issues. Large changes require an issue with a discussion before any code is committed to the codebase (a PR with an example implementation may help for clarification, but please make sure it deserves maintainer attention). Examples of large changes include:

- Refactoring thousands of lines of code
- Adding a command
- Adding a runtime dependency
- Changing the overview format, or the tiles that the defaults produce

(If you are not sure if a change is large, it's probably large.)

When proposing a large change, open an issue that explains who needs the change, why, and what the current limitations are. Make sure to use the existing [issue templates](https://github.com/geoparquet-io/tylertoo/issues/new/choose), and make sure to include a use case unless that's clearly not necessary. Proposed use cases should be closer to user stories (e.g., "A user wants to update one region of a tileset without rebuilding it") rather than a list of features (e.g., "It would be good if `merge` had a `--replace` flag").

All pull requests must follow the [PR template requirements](https://github.com/geoparquet-io/tylertoo/blob/main/.github/PULL_REQUEST_TEMPLATE.md).

### A note on AI bug reports/feature requests

Opening tickets has become incredibly cheap thanks to agents. Implementing those tickets has, too, for the same reason, which means that the bottleneck is now the time it takes for a maintainer to read your ticket, understand it, and hand it off to their own agent to implement. Sometimes this is appropriate, such as in the case of large changes (see above). But for small changes where the fix is pretty clear, we strongly prefer that tickets be accompanied by a fix PR so that maintainers are not just spending all their time [being meat proxies](https://gruhn.me/blog/2026-08-03/). (For large fixes, too, we really appreciate contributors who are willing to handle the PR themselves once maintainers have signed off on the proposal.)

### Conventions

Our code is Apache 2.0. Commits must follow [Conventional Commits](https://www.conventionalcommits.org/). Writing must follow the [Portolan prose rules](https://github.com/portolan-sdi/portolan-ops/blob/main/norms/prose.md).

### Agents and code quality

Agents are great! We use them a lot to build tylertoo. But we still expect code to be good. So:

- We enforce strict CI quality gates. Make sure your PR passes these.
- Make sure your changes include thorough, meaningful tests.
- Update docs where needed (but avoid adding a bunch of AI slop to them).
- Actually test that your code does what it claims to do -- don't just trust an agent blindly.
- Run at least one or two adversarial review passes on your PR and push the relevant fixes.

Humans are always responsible for their contributions to tylertoo, even (and especially) when using agents. Contributors must be able to explain their contributions. See our [AI policy](#aillm-tool-policy) for more detail.

### Maintainer bandwidth

Please be respectful of [maintainers' time and attention](#distractive-contributions). Generally, we try to respond to issues and PRs within a couple of days, but we can't always get to things immediately. If you think we've missed a message or forgotten something, feel free to comment on the issue or PR, but avoid sending repeated follow-ups or contacting maintainers on platforms other than GitHub.

### Security

Report security issues privately per the [security policy](https://github.com/geoparquet-io/tylertoo/blob/main/SECURITY.md), never in a public issue.

### Releasing

Maintainers follow the [release skill](https://github.com/geoparquet-io/tylertoo/blob/main/.claude/skills/release/SKILL.md).

## AI/LLM tool policy

### Purpose

Our goal with this policy is to ensure high-quality, reliable software by keeping humans in the loop. We require contributors to follow the policy below whenever using tools powered by Artificial Intelligence (AI), such as Large Language Models (LLMs).

### Policy

There must always be a human in the loop who is accountable for contributions and has read, reviewed, and understood all submitted code or text changes before asking other project members to review them. Contributors should be confident that the contribution is high enough quality that providing a review is a good use of scarce maintainer time, and they should be able to explain their work during review.

We aspire to be a welcoming community that helps new human contributors grow their expertise. Understanding that new contributors may be less confident in their contributions, we suggest starting with targeted, bite-size contributions. These are both easier for maintainers to review and more likely to be accepted.

This policy includes, but is not limited to, the following kinds of contributions:

- Code, usually in the form of a pull request
- RFCs or design proposals
- Issue or security vulnerability reporting
- Comments and feedback on pull requests

### Details

An agent may draft the diff and the PR description. The contributor must read each draft and understand it. They must approve both before review and explain any line. Tools can help with drafts, but accountability stays human. The description must explain the motivation and the implementation approach. It must also state the expected impact, plus any open questions or uncertainties.

An important implication of this policy is that it bans agents that take action in our digital spaces without human approval, such as the GitHub @claude agent. Automated review tools that publish comments without human review are also not allowed. An opt-in review tool that keeps a human in the loop is acceptable. As another example, using an LLM to generate documentation, which a contributor manually reviews for correctness and relevance, edits, and then posts as a PR, is an approved use of tools under this policy.

### Distractive contributions

The reason for our "human-in-the-loop" contribution policy is that processing patches, PRs, RFCs, comments, issues, and security alerts is not free: it takes maintainer time and energy to review those contributions. Sending the unreviewed output of an LLM to open source project maintainers extracts work from them in the form of design and code review, so we call this kind of contribution a "distractive contribution."

Our golden rule is that a contribution should give the project more value than the time it takes to review it. These ideas are captured by this quote from the book [Working in Public](https://press.stripe.com/working-in-public) by Nadia Eghbal:

> When attention is being appropriated, producers need to weigh the costs and benefits of the transaction. To assess whether the appropriation of attention is net-positive, it's useful to distinguish between extractive and non-extractive contributions. Extractive contributions are those where the marginal cost of reviewing and merging that contribution is greater than the marginal benefit to the project's producers. In the case of a code contribution, it might be a pull request that's too complex or unwieldy to review, given the potential upside.
> —Nadia Eghbal

Before the advent of LLMs, open source maintainers would often review any and all changes sent to the project because posting a change for review was a sign of interest from a potential long-term contributor. New tools enable more development but shift effort from the implementor to the reviewer, and our policy exists to ensure that we value and do not squander maintainer time.

### Handling violations

If a maintainer judges that a contribution doesn't comply with this policy, they should paste the following response to request changes:

```text
This PR does not appear to comply with our policy on tool-generated content,
and requires additional justification for why it is valuable enough to the
project for us to review it. Please see our developer policy on
AI-generated contributions in CONTRIBUTING.md.
```

The best ways to make a change less extractive and more valuable are to reduce its size or complexity or to increase its usefulness to the community. These factors are impossible to weigh objectively, and our policy leaves this determination to the maintainers.

If a contributor fails to make their change meaningfully less extractive, maintainers may lock the conversation and/or close the pull request, issue, or RFC. In case of repeated violations, the project reserves the right to temporarily or indefinitely ban the infringing person or account.

### Copyright

Artificial intelligence systems raise many questions around copyright that have yet to be answered. Our policy on AI tools is similar to our copyright policy: contributors are responsible for ensuring that they have the right to contribute code under the terms of our license (Apache-2.0), typically meaning that either they, their employer, or their collaborators hold the copyright. Using AI tools to regenerate copyrighted material does not remove the copyright, and contributors are responsible for ensuring that such material does not appear in their contributions. Contributions found to violate this policy will be removed like any other offending contribution. If a reviewer has doubts about the legal aspects of a contribution, they may ask the contributor to provide more details on the origins of a piece of code.

### Credits for this document

This policy is adapted from the [Portolan AI/LLM tool policy](https://github.com/portolan-sdi/portolan-ops/blob/main/policies/AI_POLICY.md), which is adapted from [Development Seed's AI/LLM tool policy](https://github.com/developmentseed/.github/blob/main/CODE_OF_CONDUCT.md), which is adapted from [GDAL's AI/LLM user policy](https://github.com/OSGeo/gdal/blob/ded35dc7bb817006220dcbd477d671b6dd9140f8/doc/source/community/ai_tool_policy.rst#L4), which is itself an adaptation of the [LLVM "AI Tool Use Policy"](https://github.com/llvm/llvm-project/blob/5b7ad38d6ba835e4d4acef538846931fd64a2028/llvm/docs/AIToolPolicy.md).
