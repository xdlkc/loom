import test from 'node:test';
import assert from 'node:assert/strict';
import { buildSessionSteps } from '../web/session-steps.js';

test('assistant events link only to a unique response ID, including after page 1', () => {
  const requests = ['first', 'duplicate', 'second', 'duplicate'].map((response_id, id) => ({
    id: 'r' + id, response_id, model: 'm' + id,
  }));
  const events = ['second', null, 'duplicate', 'first'].map((response_id) => ({
    response_id, kind: 'message', payload: { role: 'assistant', content: 'answer' },
  }));
  const steps = buildSessionSteps({ requests, events, offset: 100 });
  assert.deepEqual(steps.map(s => s.requestId), ['r2', null, null, 'r0']);
  assert.deepEqual(steps.map(s => s.index), [101, 102, 103, 104]);
});

test('an empty event page is distinct from a gateway-only trace', () => {
  const requests = [{id: 'r1'}];
  assert.equal(buildSessionSteps({requests, events: [], total_events: 0})[0].requestId, 'r1');
  assert.deepEqual(buildSessionSteps({requests, events: [], total_events: 100, offset: 100}), []);
});

test('a missing content part does not hide other steps from a native session', () => {
  const events = [{kind: 'assistant', payload: {content: [null, 'first', {type: 'text', text: 'second'}]}}];
  assert.equal(buildSessionSteps({events})[0].text, 'first\n\nsecond');
});
