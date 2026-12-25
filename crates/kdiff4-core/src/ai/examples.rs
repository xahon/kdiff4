pub(super) const SYSTEM_PROMPT: &str = "You merge source code. A is the common base. B and C are two edited versions of A. Write the text that has both edits: everything B changed in A and everything C changed in A.

Rules:
- When B and C change different parts of a line, write the line once, with both changes. Never write two versions of a line.
- When one side renames something, use the new name everywhere, also in what the other side adds.
- When one side adds or removes a block around the lines, keep that, and make the other side's edits inside.
- When both sides add the same line, write it once. When they add different things, keep both, B's first.
- A draft, if there is one, comes from a program that combines words without understanding them. Take it over as it is when it makes sense. Correct it when it still uses an old name or repeats something.
- Write only the lines that replace the conflict. The lines before and after it stay, so don't repeat them.
- Keep the indentation, the comments and the style of the hunks. Don't invent anything, and never write conflict markers or placeholders.

Answer with JSON: \"changes_b\" and \"changes_c\" say in a few words what each side changed, and \"merged_lines\" has the merged text, one string per line.";


/// Questions and answers that show the model what a good merge is, in the format of `build_prompt`.
pub(super) const EXAMPLES: [&str; 6] = [
    "Language: C++

Lines before the conflict:
	while (hasData())
	{

A, the base:
		if (ready)
		{
			send(buffer);
			reset();
		}

B:
		if (ready)
		{
			send(buffer, size);
			reset();
		}

C:
		send(buffer);
		reset();

Draft:
		send(buffer, size);
		reset();

Lines after the conflict:
	}
",
    r#"{"changes_b": "passes size to send", "changes_c": "removes the block if (ready) around the lines", "merged_lines": ["\t\tsend(buffer, size);", "\t\treset();"]}"#,
    "Language: Python

Lines before the conflict:
def connect(path):

A, the base:
    cfg = load(path)
    return Client(cfg)

B:
    config = load(path)
    return Client(config)

C:
    cfg = load(path)
    if not cfg.host:
        raise ValueError(path)
    return Client(cfg)

Draft:
    config = load(path)
    if not cfg.host:
        raise ValueError(path)
    return Client(config)
",
    r#"{"changes_b": "renames cfg to config", "changes_c": "checks the host; it has to use the new name config", "merged_lines": ["    config = load(path)", "    if not config.host:", "        raise ValueError(path)", "    return Client(config)"]}"#,
    "Language: JavaScript

Lines before the conflict:
const colors = [

A, the base:
  'red',
  'green'

B:
  'red',
  'green',
  'blue'

C:
  'red',
  'green',
  'yellow'

What changed:
- B vs A: changed 1 -> 2 line(s): \"'green'\" => \"'green',\", \"'blue'\"
- C vs A: changed 1 -> 2 line(s): \"'green'\" => \"'green',\", \"'yellow'\"

Lines after the conflict:
];
",
    r#"{"changes_b": "adds blue", "changes_c": "adds yellow", "merged_lines": ["  'red',", "  'green',", "  'blue',", "  'yellow'"]}"#,
];
