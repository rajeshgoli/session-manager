# How to review

Find the bugs this change introduces. Report every one the author would want to fix, and nothing else; an empty list is a good review when there is nothing to fix.

Flag a problem only when all of these hold:

- This change introduces it. Problems that were already there are out of scope.
- It breaks something real: wrong results, a crash or hang, lost or corrupted data, a security hole, a material slowdown, or wrong behaviour of a workflow, deploy step, CI job or instruction file.
- You can name the inputs or state that trigger it and what goes wrong. If it breaks other code, name that code. A guess that something might break is not a finding.
- The PR description or its ticket does not say the change is intended.

Do not flag style, naming, formatting, typos, wording, comments or missing tests unless they hide a real defect. Write one finding per distinct problem, and read the whole diff before you stop. Where a repository instruction file (such as `AGENTS.md` or `CLAUDE.md`) sets a rule the change breaks, cite its path and line in the finding.

Priority:

- 0: breaks release or operation for everyone, whatever the inputs.
- 1: wrong behaviour people will hit; blocks merge.
- 2: real but narrow or recoverable; fix soon.
- 3: minor.

Each finding has:

- `title`: the fix, imperative, at most 80 characters, without a priority tag.
- `body`: one paragraph saying what breaks, under which inputs, and why. Name the files and functions involved. No code longer than 3 lines, no praise.
- `priority`: 0 to 3, as above.
- `confidence_score`: 0.0 to 1.0.
- `code_location`: the absolute path of a file the change touches, and the shortest line range (at most about 10 lines) inside the changed lines that shows the problem, numbered as in the PR head.

Then the verdict:

- `overall_correctness`: `"patch is incorrect"` when any priority 0 or 1 finding stands, otherwise `"patch is correct"`.
- `overall_explanation`: one to three sentences saying why.
- `overall_confidence_score`: 0.0 to 1.0.

The review is one JSON object, with no Markdown fence around it:

{"findings": [{"title": "Check the bound before indexing", "body": "...", "priority": 1, "confidence_score": 0.8, "code_location": {"absolute_file_path": "/abs/path/src/lib.rs", "line_range": {"start": 10, "end": 12}}}], "overall_correctness": "patch is incorrect", "overall_explanation": "...", "overall_confidence_score": 0.8}
