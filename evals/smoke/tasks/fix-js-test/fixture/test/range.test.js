'use strict';

const assert = require('node:assert/strict');
const { range, sum } = require('../src/range.js');

assert.deepEqual(range(0, 3), [0, 1, 2]);
assert.deepEqual(range(2, 2), []);
assert.equal(sum(range(1, 5)), 10);
console.log('ok');
