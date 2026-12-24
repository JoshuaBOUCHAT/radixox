import sys; sys.path.insert(0,'/p')
from lib import *
A=dict(x.split('=') for x in open('/proc/cmdline').read().split() if '=' in x and x.startswith('w.'))
eng,mode,T,fs=A['w.eng'],A['w.mode'],float(A['w.t']),A.get('w.fs','ext4')
shq('ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up')
if A.get('w.mkfs')=='1': mkfs(fs,'/dev/vda')
SH(f'mount -t {fs} /dev/vda /mnt')
env={'RADIXOX_BIND':'0.0.0.0','RADIXOX_PASSWORD':'x'} if eng=='rx' else {'bind':'0.0.0.0','protected-mode':'no'}
if A.get('w.direct')=='1': env['RADIXOX_MAXMEMORY']='268435456'
if eng=='rx': 
    s=subprocess.Popen(['/p/radixox'],env=dict(os.environ,RADIXOX_PORT='7000',RADIXOX_DIR='/mnt',RADIXOX_SAVE='',RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC=mode,RADIXOX_MAXCLIENTS='64',**env))
else: s=subprocess.Popen(['valkey-server','--port','7000','--dir','/mnt','--save','','--appendonly','yes','--appendfsync',mode,'--bind','0.0.0.0','--protected-mode','no','--loglevel','warning'])
print(shq('ip addr').stdout.decode()); time.sleep(T); print('PANIQUE'); open('/proc/sysrq-trigger','w').write('c')
