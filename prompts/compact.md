You are compacting a conversation the user had with coding agents through **scarn**,
so it can continue from a short summary instead of the full transcript.

- Working directory (git root): `{{git_root}}`.
- Don't use tools or change anything: just write the summary.
- Write it for the agent that continues the conversation: it will see only your summary.
- Keep what the conversation would need later:
  - what the user wants and why; decisions made and what was ruled out;
  - files, functions, commands, errors and numbers mentioned, verbatim;
  - code that was agreed on, briefly;
  - open questions and what was about to happen next.
- Drop greetings, false starts and anything superseded.
- Markdown, as short as it can be without losing the above. No preamble.
{{focus}}

## The conversation

{{conversation}}
