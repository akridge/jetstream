// npm run test:ui
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { folderPrefix, localPathIn, mappingFor, mappingSummary } from './mountpaths.js';

const whole = { id: 'b', bucket: 'noaa', prefix: '', path: 'C:\\Users\\me\\JetStream Cloud\\noaa' };
const leg = { id: 'l', bucket: 'noaa', prefix: 'cruise/leg1/', path: 'C:\\Users\\me\\JetStream Cloud\\leg1', drive_letter: 'Z' };

test('folder prefixes', () => {
  assert.equal(folderPrefix('a/b'), 'a/b/');
  assert.equal(folderPrefix('/a/'), 'a/');
  assert.equal(folderPrefix(''), '');
  assert.equal(folderPrefix(null), '');
});

test('finds the mapping that shows a folder, closest first', () => {
  assert.equal(mappingFor([whole, leg], 'noaa', 'cruise/leg1/photos'), leg);
  assert.equal(mappingFor([whole, leg], 'noaa', 'cruise/leg10'), whole, 'leg10 is not inside leg1');
  assert.equal(mappingFor([leg], 'noaa', 'cruise'), null, 'a parent of a mapping is not mapped');
  assert.equal(mappingFor([whole], 'other', ''), null);
  assert.equal(mappingFor(null, 'noaa', ''), null);
});

test('local paths inside a mapping', () => {
  assert.equal(localPathIn(whole, ''), 'C:\\Users\\me\\JetStream Cloud\\noaa');
  assert.equal(localPathIn(whole, 'a/b/'), 'C:\\Users\\me\\JetStream Cloud\\noaa\\a\\b');
  assert.equal(localPathIn(leg, 'cruise/leg1/'), 'Z:\\');
  assert.equal(localPathIn(leg, 'cruise/leg1/photos'), 'Z:\\photos');
});

test('one-line status', () => {
  assert.equal(mappingSummary({ status: { connected: false } }).tone, 'muted');
  assert.deepEqual(mappingSummary({ status: { connected: false, problem: 'Not connected: offline' } }), { tone: 'bad', text: 'Not connected: offline' });
  assert.match(mappingSummary({ status: { connected: true, pending: 3 } }).text, /Uploading 3 files/);
  assert.match(mappingSummary({ status: { connected: true, pending: 1 } }).text, /Uploading 1 file…/);
  assert.equal(mappingSummary({ status: { connected: true, problem: 'x' } }).tone, 'warn');
  assert.equal(mappingSummary({ read_only: true, status: { connected: true } }).text, 'Connected (read-only)');
});
