import test from 'node:test';
import assert from 'node:assert/strict';
import {EventEmitter} from 'node:events';
import {operationTimeoutMs,BASE_TIMEOUT_MS,SEND_TIMEOUT_MS,PART_TIMEOUT_MS} from '../src/send-tools.mjs';
import {createSerialWorker} from '../src/serial-worker.mjs';

test('send_message deadline grows with each attachment part and the caption after them',()=>{
 assert.equal(operationTimeoutMs('kakao_status',{}),BASE_TIMEOUT_MS);
 assert.equal(operationTimeoutMs('kakao_send_message',{text:'hi'}),SEND_TIMEOUT_MS);
 assert.equal(operationTimeoutMs('kakao_send_message',{attachment_paths:['/a']}),SEND_TIMEOUT_MS+PART_TIMEOUT_MS);
 assert.equal(operationTimeoutMs('kakao_send_message',{attachment_paths:['/a','/b'],text:'caption'}),SEND_TIMEOUT_MS+3*PART_TIMEOUT_MS);
 assert.equal(operationTimeoutMs('kakao_send_message',{attachment_paths:Array(10).fill('/a'),text:'caption'}),885000);
 // The identity budgets alone (10 s recheck per part, 90 s preflight) must fit inside these deadlines.
 assert.ok(SEND_TIMEOUT_MS>=90000+30000+20000&&PART_TIMEOUT_MS>=40000+20000);
});

test('the serial worker takes each job deadline from the operation and its arguments',()=>{
 const seen=[],delays=[];
 const proc=Object.assign(new EventEmitter(),{stdin:Object.assign(new EventEmitter(),{write:()=>true}),stdout:new EventEmitter()});
 const worker=createSerialWorker({spawnChild:()=>proc,encode:(id,op,args)=>({id,op,args}),pureReads:new Set(),
  timeoutMs:(op,args)=>{seen.push([op,args]);return operationTimeoutMs(op,args);},now:()=>0,
  setTimer:(fn,ms)=>{delays.push(ms);return {unref(){}};},clearTimer:()=>{}});
 const args={attachment_paths:['/a','/b']};
 worker.run('kakao_send_message',args).catch(()=>{});
 assert.deepEqual(seen,[['kakao_send_message',args]]);
 assert.equal(delays[0],SEND_TIMEOUT_MS+2*PART_TIMEOUT_MS);
 worker.close();
});
