// What an app in Node does: `node pipe-client.mjs <state folder> <op>` sends one request to the
// service and prints the answer.
import { readFileSync } from 'node:fs';
import { connect } from 'node:net';
import { join } from 'node:path';

const [, , folder, op] = process.argv;
const sock = join(folder, 'sock');
// On Windows `sock` is a file that names the pipe; read it at every connect.
const name = process.platform === 'win32' ? readFileSync(sock, 'utf8') : sock;
if (process.platform === 'win32' && !/^\\\\\.\\pipe\\lightbulb-[0-9a-f]{32}$/.test(name)) {
  throw new Error(`not a Lightbulb pipe: ${name}`);
}
const s = connect(name, () => s.write(`${JSON.stringify({ id: 7, op })}\n`));
let got = '';
s.setEncoding('utf8').on('data', (d) => {
  got += d;
  if (got.includes('\n')) {
    console.log(got.split('\n')[0]);
    s.end();
  }
});
