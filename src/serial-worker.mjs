export class WorkerError extends Error {
 constructor(detail){super('Local reader request failed: '+detail.code);this.name='WorkerError';this.detail=detail;}
}
// A backend error proves nothing about a partial local effect, so only a pure read reports no effect.
export class WorkerReplyError extends Error {
 constructor(message,code,effect='unknown'){super(message);this.name='WorkerReplyError';this.detail={code:typeof code==='string'&&/^[a-z_]{1,40}$/.test(code)?code:'operation_failed',retryable:false,stage:'completed',effect};}
}
export function createSerialWorker({spawnChild,encode,pureReads,timeoutMs,maxQueue=16,maxLineBytes=16*1024*1024,terminate=proc=>proc.kill('SIGTERM'),forceKill=proc=>proc.kill('SIGKILL'),killGraceMs=5000,backoffBaseMs=250,backoffMaxMs=8000,circuitFailures=5,circuitOpenMs=60000,now=Date.now,setTimer=setTimeout,clearTimer=clearTimeout}) {
 const queue=[],retiring=new Set();
 let child=null,active=null,generation=0,sequence=0,closed=null,drained=null,failures=0,recovering=false,retryAt=0,wakeTimer=null;
 const notStarted=(code,stage,extra)=>new WorkerError({code,retryable:code!=='worker_closed',stage,effect:'none',...extra});
 const interrupted=(code,job)=>new WorkerError({code,retryable:job.read&&code!=='worker_closed',stage:'running',effect:job.read?'none':'unknown'});
 const remove=job=>{const index=queue.indexOf(job);if(index>=0)queue.splice(index,1);};
 const state=()=>closed?'closed':child?(active||!child.ready?'running':'idle'):recovering?'backoff':'cold';
 function settle(job,error,result){
  if(job.settled)return;
  job.settled=true;job.signal?.removeEventListener('abort',job.onAbort);
  if(job!==active)clearTimer(job.timer);
  error?job.reject(error):job.resolve(result);
 }
 function release(record){clearTimer(record.killTimer);if(retiring.delete(record)&&!retiring.size)drained?.();}
 function stopped(record){record.exited=true;release(record);}
 function retire(){
  const old=child;child=null;
  if(!old)return;
  try{terminate(old.proc);}catch{}
  if(old.exited)return;
  retiring.add(old);
  old.killTimer=setTimer(()=>{try{forceKill(old.proc);}catch{}release(old);},killGraceMs);old.killTimer?.unref?.();
 }
 function schedule(){
  if(closed||wakeTimer||!queue.length)return;
  wakeTimer=setTimer(()=>{wakeTimer=null;pump();},Math.max(0,retryAt-now()));
 }
 function failed(){
  failures++;recovering=true;
  retryAt=now()+(failures>=circuitFailures?circuitOpenMs:Math.min(backoffBaseMs*2**(failures-1),backoffMaxMs));
  for(const job of [...queue])if(!job.read||failures>=circuitFailures){remove(job);settle(job,notStarted(job.read?'worker_unavailable':'worker_recovering','queued',job.read?{retry_after_ms:retryAt-now()}:{}));}
  schedule();
 }
 function failChild(record,code){
  if(closed||!record||child!==record)return;
  const job=active;
  retire();
  if(job){active=null;clearTimer(job.timer);settle(job,interrupted(code,job));}
  failed();
 }
 function answer(record,line){
  const job=active;let reply;
  try{reply=JSON.parse(line);}catch{}
  if(!job||!reply||typeof reply!=='object'||Array.isArray(reply)||reply.id!==job.id||(typeof reply.error==='string')===Object.hasOwn(reply,'result'))return failChild(record,'worker_protocol');
  active=null;clearTimer(job.timer);failures=0;recovering=false;
  if(typeof reply.error==='string')settle(job,new WorkerReplyError(reply.error,reply.code,job.read?'none':'unknown'));else settle(job,null,reply.result);
  pump();
 }
 function receive(record,chunk){
  let start=0,index;
  while(child===record&&(index=chunk.indexOf(10,start))!==-1){
   record.parts.push(chunk.subarray(start,index));record.size+=index-start;start=index+1;
   if(record.size>maxLineBytes)return failChild(record,'worker_protocol');
   const line=Buffer.concat(record.parts).toString('utf8');record.parts=[];record.size=0;
   answer(record,line);
  }
  if(child!==record||start===chunk.length)return;
  record.parts.push(chunk.subarray(start));record.size+=chunk.length-start;
  if(record.size>maxLineBytes)failChild(record,'worker_protocol');
 }
 function start(){
  const record={generation:++generation,ready:false,exited:false,parts:[],size:0};
  try{record.proc=spawnChild();}catch{failed();return;}
  child=record;
  const {proc}=record;
  proc.once('spawn',()=>{if(child===record){record.ready=true;pump();}});
  proc.on('error',()=>{if(!record.ready)stopped(record);failChild(record,'worker_crashed');});
  proc.on('exit',()=>{stopped(record);failChild(record,'worker_crashed');});
  proc.stdin.on('error',()=>failChild(record,'worker_write_failed'));
  proc.stdout.on('data',chunk=>receive(record,chunk));
 }
 function dispatch(){
  const job=queue.shift(),record=child;
  if(now()>=job.deadlineAt){settle(job,notStarted('queue_timeout','queued'));return pump();}
  active=job;job.dispatched=true;
  record.proc.stdin.write(JSON.stringify(encode(job.id,job.op,job.args))+'\n',error=>{if(error)failChild(record,'worker_write_failed');});
 }
 function pump(){
  if(closed||active||!queue.length)return;
  if(child){if(child.ready)dispatch();return;}
  if(recovering){
   for(const job of queue.filter(job=>!job.read)){remove(job);settle(job,notStarted('worker_recovering','queued'));}
   if(!queue.length)return;
   if(now()<retryAt)return schedule();
  }
  start();
 }
 function expire(job){
  if(job===active)return failChild(child,'execution_timeout');
  if(job.settled)return;
  remove(job);settle(job,notStarted('queue_timeout','queued'));
 }
 function cancel(job){
  if(job.settled)return;
  if(!job.dispatched){remove(job);return settle(job,notStarted('cancelled','queued'));}
  // The child finishes a started local effect; its reply is discarded and its deadline still applies.
  if(!job.read)return settle(job,interrupted('cancelled',job));
  // A deliberate interrupt adds no failure or backoff, but the replacement child must still start with a read before any effect.
  retire();active=null;clearTimer(job.timer);recovering=true;settle(job,interrupted('cancelled',job));
  pump();
 }
 function run(op,args={},{signal,deadlineAt}={}){
  return new Promise((resolve,reject)=>{
   const read=pureReads.has(op);
   if(closed)return reject(notStarted('worker_closed','admission'));
   if(signal?.aborted)return reject(notStarted('cancelled','admission'));
   if(recovering&&!read)return reject(notStarted('worker_recovering','admission'));
   if(recovering&&failures>=circuitFailures&&now()<retryAt)return reject(notStarted('worker_unavailable','admission',{retry_after_ms:retryAt-now()}));
   if(queue.length>=maxQueue)return reject(notStarted('queue_full','admission'));
   const limit=now()+(typeof timeoutMs==='function'?timeoutMs(op,args):timeoutMs);
   const job={id:++sequence,op,args,read,signal,resolve,reject,dispatched:false,settled:false,deadlineAt:Math.min(limit,Number.isFinite(deadlineAt)?deadlineAt:limit)};
   if(job.deadlineAt<=now())return reject(notStarted('queue_timeout','admission'));
   job.timer=setTimer(()=>expire(job),Math.max(0,job.deadlineAt-now()));
   if(signal){job.onAbort=()=>cancel(job);signal.addEventListener('abort',job.onAbort,{once:true});}
   queue.push(job);pump();
  });
 }
 function close(){
  if(closed)return closed;
  closed=new Promise(resolve=>{drained=resolve;});
  clearTimer(wakeTimer);wakeTimer=null;
  const job=active;active=null;
  retire();
  if(job){clearTimer(job.timer);settle(job,interrupted('worker_closed',job));}
  for(const queued of queue.splice(0))settle(queued,notStarted('worker_closed','queued'));
  // Shutdown must not finish before a child that ignores SIGTERM receives its forced kill.
  for(const record of retiring)record.killTimer?.ref?.();
  if(!retiring.size)drained();
  return closed;
 }
 return {run,close,state};
}
