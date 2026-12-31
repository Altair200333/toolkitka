import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { claudeRoots, codexRoots } from '../core/config.ts';

test('codex homes: .codex keeps codex:main, .codex-<name> needs sessions/', () => {
  const home = mkdtempSync(join(tmpdir(), 'chm-home-'));
  try {
    for (const d of ['.codex', '.codex-work/sessions', '.codex-empty', '.codexx/sessions', '.claude/projects', '.claude-acc1/projects', '.claude-bare']) {
      mkdirSync(join(home, d), { recursive: true });
    }
    assert.deepEqual(codexRoots(home), [
      { rootId: 'codex:main', app: 'codex', rootPath: join(home, '.codex'), label: 'Codex CLI' },
      { rootId: 'codex:work', app: 'codex', rootPath: join(home, '.codex-work'), label: 'Codex CLI (work)' },
    ]);
    assert.deepEqual(claudeRoots(home).map((r) => r.rootId), ['claude:main', 'claude:acc1']);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test('codex homes: none in an empty or missing home', () => {
  const home = mkdtempSync(join(tmpdir(), 'chm-home-'));
  try {
    assert.deepEqual(codexRoots(home), []);
    assert.deepEqual(codexRoots(join(home, 'missing')), []);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});
