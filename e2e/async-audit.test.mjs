import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { sites, problems, leftovers, inherited, inventory } from '../scripts/async-audit.mjs';

const code = `pub async fn install() {
    tokio::spawn(async move { go().await });
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn t() {
        tokio::spawn(async {});
    }
}
fn after() {
    // tokio::spawn(old())
    std::thread::spawn(|| {});
}
`;
test('finds detached work by function, and not in tests or comments', () => {
  assert.deepEqual(sites(code, 'x.rs').map(s => s.fn), ['install', 'after']);
});
test('an unlisted one and one with no reason are refused; one that is gone is only said', () => {
  const found = sites(code, 'x.rs');
  const listed = { 'x.rs install': { class: 'operation', why: 'x' }, 'x.rs after': { class: 'stream', why: 'x' } };
  assert.deepEqual(problems(found, listed), []);
  assert.match(problems(found, { 'x.rs install': listed['x.rs install'] })[0], /x\.rs:13 \(after\)/);
  const gone = { ...listed, 'x.rs gone': listed['x.rs after'] };
  assert.deepEqual([problems(found, gone), leftovers(found, gone)], [[], ['x.rs gone']]);
  assert.match(problems(found, { ...listed, 'x.rs after': { class: 'stream', why: '' } })[0], /needs one of/);
});
test('only the change that adds one is refused', () => {
  const found = sites(code, 'x.rs'), old = code.replace('fn after() {', 'fn after() {}\nfn other() {');
  assert.deepEqual(inherited(found, {}, () => code).map(s => s.fn), ['install', 'after'], 'already on main');
  assert.deepEqual(inherited(found, {}, () => old).map(s => s.fn), ['install'], 'after is new here');
  assert.deepEqual(inherited(found, {}, () => ''), [], 'a new file');
  assert.equal(inherited(found, {}, () => null).length, 2, 'main cannot be read');
});
test('every one in this tree is listed and the page is current', () => {
  assert.ok(inventory().length > 50, 'the scan read the server');
  execFileSync('node', ['scripts/async-audit.mjs', '--check'], { stdio: 'pipe' });
});
