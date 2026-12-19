// What an app in Node does (docs/socket.md): `node pipe-client.mjs <state folder> <op>` sends one
// request to the service and prints the answer.
import { readFileSync } from 'node:fs';
import { connect } from 'node:net';
import { join } from 'node:path';

const [, , folder, op] = process.argv;
let name = join(folder, 'sock');
// On Windows `sock` is a file: the pipe's name, and the proof it must greet with. Read it at
// every connect.
let hello = '';
if (process.platform === 'win32') {
  const text = readFileSync(name, 'utf8');
  const m = /^(\\\\\.\\pipe\\lightbulb-[0-9a-f]{32})\n([0-9a-f]{32})$/.exec(text);
  if (!m) throw new Error('sock does not name a Lightbulb pipe');
  name = m[1];
  hello = `{"event":"hello","proof":"${m[2]}"}`;
}

const fail = (why) => {
  console.error(why);
  process.exit(1);
};
const s = connect(name);
// Connecting and the greeting, together.
const timer = setTimeout(() => fail('the service did not answer'), 2000);
let proved = false;
let answered = false;
const ready = () => {
  proved = true;
  clearTimeout(timer);
  s.write(`${JSON.stringify({ id: 7, op })}\n`);
};
const line = (l) => {
  if (!proved) return l === hello ? ready() : fail('not the service');
  console.log(l);
  answered = true;
  s.end(); // only now: on Windows it closes both ways
};

let got = '';
s.setEncoding('utf8');
if (!hello) s.on('connect', ready);
s.on('error', (e) => fail(e.message));
s.on('close', () => answered || fail('the service did not answer'));
s.on('data', (d) => {
  got += d;
  for (let i; (i = got.indexOf('\n')) >= 0; ) {
    const l = got.slice(0, i);
    got = got.slice(i + 1);
    line(l);
  }
});
