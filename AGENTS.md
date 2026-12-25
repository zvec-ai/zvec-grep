# zg agent guidelines

## Documentation

Write concise READMEs for both humans and agents.

Use clear names, code structure, and tests to make the implementation
easy to follow. Avoid repeating what the code, public APIs, tests, or CLI
help already make clear.

Do not add standalone design documents, implementation notes, or separate
examples unless explicitly requested.

Keep implementation guidance close to the code it describes. When
documented behavior changes, update the existing guide and link to it
from other documents as needed.

If you change any README, show the human reviewer the README diff and
call out any documented behavior, command, or prerequisite you removed or
changed. Ask them to read the diff and explicitly confirm before merge
that they read and approve the README changes.

## Backward compatibility

Do not add compatibility layers, aliases, argument mappings, or migration
logic solely to preserve unreleased behavior.

For changes that affect compatibility with a released version, tell the
reviewer which versions are affected and what users need to do.

## Direct and server modes

Keep direct and server modes consistent. Allow their behavior to differ
only when there is a sound reason, and explain why the difference is
necessary.
