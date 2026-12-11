import { createHmac, randomUUID, timingSafeEqual } from 'node:crypto';
import { lookup } from 'node:dns/promises';
import { request } from 'node:https';
import { BlockList, isIP } from 'node:net';

const blocked = new BlockList();
for (const [ip, bits] of [['0.0.0.0',8],['10.0.0.0',8],['100.64.0.0',10],['127.0.0.0',8],['169.254.0.0',16],['172.16.0.0',12],['192.0.0.0',24],['192.0.2.0',24],['192.168.0.0',16],['198.18.0.0',15],['198.51.100.0',24],['203.0.113.0',24],['224.0.0.0',4],['240.0.0.0',4]]) blocked.addSubnet(ip,bits,'ipv4');
const globalV6 = new BlockList();
globalV6.addSubnet('2000::',3,'ipv6');
for (const [ip,bits] of [['2001::',23],['2001:db8::',32],['2002::',16],['3fff::',20]]) blocked.addSubnet(ip,bits,'ipv6');
export function publicAddress(address) {
  const family = isIP(address);
  return family === 4 ? !blocked.check(address,'ipv4') : family === 6 && globalV6.check(address,'ipv6') && !blocked.check(address,'ipv6');
}
export function callbackURL(value) {
  const url = new URL(value);
  if (url.protocol !== 'https:' || url.username || url.password || url.hash || (url.port && url.port !== '443') || url.href.length > 2048) throw Error('Invalid callback URL');
  const host = url.hostname.replace(/^\[|\]$/g,'');
  if (isIP(host) || !host.includes('.') || host.endsWith('.localhost') || host.endsWith('.local')) throw Error('Public callback hostname required');
  return url.href;
}
export function signingKey(secret) {
  if (typeof secret !== 'string' || !/^whsec_[A-Za-z0-9+/]+={0,2}$/.test(secret)) throw Error('Invalid signing secret');
  const key = Buffer.from(secret.slice(6),'base64');
  if (key.length < 24 || key.length > 64 || key.toString('base64').replace(/=+$/,'') !== secret.slice(6).replace(/=+$/,'')) throw Error('Invalid signing secret');
  return key;
}
export function signedHeaders(subscription, id, body, now = Date.now()) {
  const timestamp = String(Math.floor(now/1000));
  const secrets = [subscription.secret];
  if (subscription.previous_secret && now - new Date(subscription.rotated_at).getTime() < 300000) secrets.push(subscription.previous_secret);
  const signature = secrets.map(secret => 'v1,' + createHmac('sha256',signingKey(secret)).update(`${id}.${timestamp}.${body}`).digest('base64')).join(' ');
  return {'Content-Type':'application/json','webhook-id':id,'webhook-timestamp':timestamp,'webhook-signature':signature,'X-MCP-Subscription-Id':subscription.id};
}
// Resolve at every connection and pin that address; never follow a redirect or reuse a socket.
export async function postWebhook(subscription, payload, { resolve = lookup, send = request } = {}) {
  const url = new URL(callbackURL(subscription.callback_url));
  const body = JSON.stringify(payload);
  if (Buffer.byteLength(body) > 262144) throw Error('Event payload too large');
  const headers = signedHeaders(subscription,payload.eventId || `verification_${randomUUID()}`,body);
  return new Promise((accept,reject) => {
    const req = send(url, {method:'POST',headers,agent:false,signal:AbortSignal.timeout(10000),
      lookup(host,options,done) {
        resolve(host,{all:true,verbatim:true}).then(addresses => {
          if (!addresses.length || addresses.some(a=>!publicAddress(a.address))) return done(Error('Non-public callback address'));
          const selected = addresses[0];
          done(null,options.all ? [selected] : selected.address,selected.family);
        },()=>done(Error('Callback DNS failed')));
      }}, res => {
      const chunks=[]; let size=0;
      res.on('data',chunk=>{ size+=chunk.length; if(size>16384) res.destroy(Error('Callback response too large')); else chunks.push(chunk); });
      res.on('error',reject);
      res.on('end',()=>accept({status:res.statusCode,body:Buffer.concat(chunks).toString('utf8')}));
    });
    req.on('error',()=>reject(Error('Callback connection failed')));
    req.end(body);
  });
}
export async function verifyCallback(subscription, post = postWebhook) {
  const challenge = randomUUID();
  const response = await post(subscription,{type:'verification',challenge});
  let returned;
  try { returned = JSON.parse(response.body).challenge; } catch {}
  if (response.status < 200 || response.status >= 300 || typeof returned !== 'string' || Buffer.byteLength(returned) !== Buffer.byteLength(challenge) || !timingSafeEqual(Buffer.from(returned),Buffer.from(challenge))) throw Error('Callback verification failed');
}
