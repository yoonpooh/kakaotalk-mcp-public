"""Compare KakaoTalk MCP catalog and 50-message responses in an isolated tunnel."""
import json, os, resource, shutil, statistics, subprocess, sys, tempfile, time
from pathlib import Path

FAKE = """
import sys,json
messages = [dict(room_id="7:0",message_id=str(i)+":1",text="합성 메시지 "*20,sender="test",room_name="fixture",type="text",newer_than_last_seen=True) for i in range(50)]
for line in sys.stdin:
    r=json.loads(line)
    assert r["name"]=="kakao_read_messages" and r["args"]=={"room_id":"7:0","offset":0,"limit":50}
    print(json.dumps(dict(id=r["id"],result=dict(messages=messages,next_offset=50)),ensure_ascii=False),flush=True)
"""
def cpu():
    r=resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime+r.ru_stime

def trial(path):
    with tempfile.TemporaryDirectory() as d:
        root=Path(d)
        (root/'src').mkdir()
        (root/'src/worker.py').write_text(FAKE)
        (root/'dist').mkdir()
        binary=root/'dist'/path.name
        os.link(path,binary)
        cmd=([shutil.which('node')] if path.suffix=='.mjs' else [])+[str(binary),'--tunnel']
        env=dict(HOME=d,PATH='/usr/bin:/bin',KAKAOTALK_STATE_DIR=d)
        before=cpu()
        start=time.monotonic()
        with subprocess.Popen(cmd,cwd=d,env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True) as p:
            def call(i,method,params):
                print(json.dumps(dict(jsonrpc='2.0',id=i,method=method,params=params)),file=p.stdin,flush=True)
                a=json.loads(p.stdout.readline())
                assert a['id']==i and not a['result'].get('isError'),a.get('error')
                return a['result']
            catalog=call(1,'tools/list',{})
            assert len(catalog['tools'])==17
            ready=time.monotonic()
            for i in range(102):
                r=call(2+i,'tools/call',dict(name='list_chat_messages',arguments={'room_id':'7:0'}))
                data=r['structuredContent']
                assert len(data['messages'])==50 and data['has_more'] and data['messages'][-1]['message_id']=='49:1'
                if i==1: warm=time.monotonic()
            stop=time.monotonic()
            rss=int(subprocess.check_output(['ps','-o','rss=','-p',str(p.pid)]))
            p.stdin.close()
            assert p.wait(timeout=5)==0
        return (catalog,data),[(ready-start)*1000,(stop-warm)*10,rss/1024,(cpu()-before)*1000]

if __name__=='__main__':
    if len(sys.argv)!=3:
        sys.exit('usage: bench-tunnel.py /path/to/previous/server.mjs /path/to/bin/kakaotalk-mcp')
    samples={p:[] for p in sys.argv[1:]}
    ref=None
    for i in range(5):
        for p,rows in samples.items():
            result,row=trial(Path(p).resolve())
            if ref is None: ref=result
            assert ref==result,'catalog or structured response changed'
            rows.append(row)
    for p,rows in samples.items():
        print(p,'median [min,max]')
        for key,values in zip(('ready_ms','call_ms','server_RSS_MiB','child_cpu_ms'),zip(*rows)):
            print(key,*[round(f(values),2) for f in (statistics.median,min,max)])
