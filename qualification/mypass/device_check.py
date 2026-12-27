# Disposable host and ADB profiles. No installed app or existing vault is accessed.
import os, subprocess as sp, json, threading, time, tempfile, select
from pathlib import Path
import pair
import argparse
def check_mount(pc,phone,account):
    peer=next(d['id'] for d in phone.account()['devices'] if d['local'])
    with sp.Popen(**pc.command(pc.bin+'/centeral-passwords','--watch'), stdout=sp.PIPE) as notifications:
        try:
            time.sleep(1)
            phone.run(phone.bin+'/centeral-passwords','--notify',account,'all')
            for _ in range(5):
                if select.select([notifications.stdout],[],[],8)[0] and notifications.stdout.readline().strip()==b'sync':
                    print('PASS Android broadcast to Linux',flush=True)
                    break
            else: raise RuntimeError('missed broadcast')
            pc.run(pc.bin+'/centeral-passwords','--notify',account,peer)
            print('PASS Linux provider accepted targeted send',flush=True)
        finally:
            notifications.terminate()
    runner=sp.Popen(**phone.command(phone.bin+'/centeral-folders','--serve',account),stdin=sp.PIPE,stdout=sp.PIPE,text=True)
    def reply():
        for line in runner.stdout:
            q=json.loads(line)
            entry=dict(id='sample',mime='text/plain',name='sample.txt',size=7)
            answer={'roots':[dict(id='tree',name='Share',mime='vnd.android.document/directory',size=0)],'list':[entry],'stat':entry,
                'read':dict(hex=b'example'[q.get('offset',0):][:q.get('length',7)].hex())}
            print(json.dumps(answer[q['op']]),file=runner.stdin,flush=True)
    threading.Thread(target=reply,daemon=True).start()
    try:
        time.sleep(1)
        with tempfile.TemporaryDirectory(dir=pc.root) as mount:
            proc=sp.Popen(**pc.command('/usr/lib/mysync/drive',mount))
            try:
                pair.wait_for("mount",lambda: os.path.ismount(mount),6)
                files=list(Path(mount).glob('*/Share/sample.txt'))
                assert len(files)==1 and files[0].read_bytes()==b'example'
                print('PASS FUSE read from phone with synthetic file adapter',flush=True)
            finally:
                if os.path.ismount(mount): sp.run(['fusermount3','-u',mount],check=True)
                proc.wait(timeout=10)
    finally:
        runner.stdin.close();runner.terminate();runner.wait(timeout=8)

if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--serial', required=True)
    args = parser.parse_args()
    kit = Path.cwd()
    if not __debug__:
        raise RuntimeError('run with assertions enabled')
    with tempfile.TemporaryDirectory(dir=kit) as home, pair.phone(kit/'android', args.serial) as mobile:
        pc = pair.Host(home, kit/'linux')
        pair.test(pc, mobile, check=check_mount)
