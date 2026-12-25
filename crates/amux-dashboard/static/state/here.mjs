// What waits on THIS device, as rows of the Background list (ops.mjs): changes and
// messages in the outbox, uploads, dictation, recordings and drafts, and the lost
// connection itself. Each queue keeps its own storage, retries and rules; this only
// says where each item is, in the words and with the buttons everything else has.
export const QUIET_MS = 3000;   // an ordinary send is over before anyone could read it

const row = o => ({local:true, note:'', attempt:1, max_attempts:1, done:null, total:null, open:'', finished_at:null, ...o});

/** One queued item. `failed`: it stopped and a person decides. */
export function hereRow({id, kind, title, at, tries = 0, error = '', failed = false, sending = false, checking = false, online = true, clear = true, retry = true, done, total}, now = Date.now()) {
  const say = failed ? '' : !online ? 'Saved on this device. Sent when the connection is back'
    : checking ? 'Checking whether it arrived'
    : sending ? 'Sending' : error ? 'Will be tried again · ' + error : 'Waiting to be sent';
  return row({id:'here:' + kind + ':' + id, kind:'here.' + kind, key:String(id), title,
    phase:failed ? 'failed' : sending && online ? 'running' : 'waiting', say, idle:!failed && !online, error:failed ? error || 'It was not sent' : null,
    attempt:Math.max(1, tries), created_at:at || now, updated_at:at || now, finished_at:failed ? at || now : null, done, total,
    can_retry:retry && (failed || (online && !sending)), can_clear:clear});
}

export function offlineRow({offline, device, waiting, since, copies}) {
  if (!offline) return null;
  return row({id:'here:connection:' + since, kind:'here.connection', key:'connection', phase:'waiting', idle:true, float:true,
    title:device ? 'This device is offline' : 'amux cannot be reached',
    say:(waiting ? waiting + (waiting === 1 ? ' change is' : ' changes are') + ' saved here and will be sent' : 'What you do now is saved here and sent') + ' when it is back. Trying by itself' + (copies ? '. Showing copies saved here, the oldest from ' + copies : ''),
    created_at:since, updated_at:since, can_retry:true, can_clear:false});
}

/** Rows worth showing: a failure at once, anything else once it has taken a while. */
export function worthShowing(rows, now = Date.now()) {
  return rows.filter(r => r && (r.phase === 'failed' || r.idle || now - r.created_at > QUIET_MS));
}
