'use strict';

// Return the integers from start (inclusive) to end (exclusive).
function range(start, end) {
  const values = [];
  for (let value = start; value <= end; value += 1) {
    values.push(value);
  }
  return values;
}

function sum(values) {
  return values.reduce((total, value) => total + value, 0);
}

module.exports = { range, sum };
