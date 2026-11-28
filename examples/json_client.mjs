// Minimal example UI client for `rustard --json` (Node 18+, no dependencies).
//
//   node examples/json_client.mjs "create hello.py that prints the date"
//
// It spawns rustard as a subprocess, sends one prompt, prints the streamed events, answers
// approval requests with "allow", and quits when the turn is done. A real UI does the same
// thing, but renders the events in panes instead of printing them.

import { spawn } from 'node:child_process';
import readline from 'node:readline';

const bin = process.env.RUSTARD_BIN || 'rustard';
const prompt = process.argv.slice(2).join(' ') || 'List the files in this folder.';

const agent = spawn(bin, ['--json'], { stdio: ['pipe', 'pipe', 'inherit'] });
const send = (req) => agent.stdin.write(JSON.stringify(req) + '\n');

let sentPrompt = false;
readline.createInterface({ input: agent.stdout }).on('line', (line) => {
  let ev;
  try { ev = JSON.parse(line); } catch { return; }
  switch (ev.type) {
    case 'ready':
      console.log(`[ready] rustard ${ev.version} · protocol ${ev.protocol} · ${ev.provider}/${ev.model}`);
      send({ type: 'providers' });
      break;
    case 'providers':
      console.log('[providers]', ev.providers.map((p) => `${p.current ? '*' : ''}${p.name}${p.has_key ? '' : '(no key)'}`).join(' '));
      if (!sentPrompt) { sentPrompt = true; send({ type: 'prompt', text: prompt }); }
      break;
    case 'text': process.stdout.write(ev.delta); break;
    case 'thinking': process.stdout.write(`\x1b[2m${ev.delta}\x1b[0m`); break;
    case 'code_stream': process.stdout.write(`\x1b[36m${ev.delta}\x1b[0m`); break;
    case 'tool_call': console.log(`\n[tool] ${ev.name}(${ev.summary})`); break;
    case 'tool_output': console.log(`  | ${ev.chunk}`); break;
    case 'tool_result': console.log(`[${ev.ok ? 'ok' : 'failed'}] ${ev.output.split('\n')[0]}`); break;
    case 'approval_request':
      console.log(`\n[approval] ${ev.tool}: ${ev.summary} -> allow`);
      send({ type: 'approve', id: ev.id, decision: 'allow' });
      break;
    case 'error': console.log(`\n[error] ${ev.msg}`); break;
    case 'done':
      console.log('\n[done]');
      send({ type: 'state' });
      break;
    case 'state':
      console.log(`[state] session ${ev.session_id} · ${ev.messages} messages · context ${ev.context.used}/${ev.context.window}`);
      send({ type: 'quit' });
      break;
  }
});
agent.on('exit', (code) => process.exit(code ?? 0));
