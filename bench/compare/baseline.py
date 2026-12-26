# The runtime alone, for the baselines: RSS of a bare Python process (numpy loaded, as in every engine run) and its
# CPU over the idle window.
import json, os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lib  # noqa: E402
idle = int(sys.argv[sys.argv.index('--idle') + 1]) if '--idle' in sys.argv else 60
s = lib.proc(); time.sleep(idle)
print(json.dumps({'engine': 'py-bare', 'runtime': 'python ' + sys.version.split()[0], 'rssMb': s['rssMb'], 'threads': s['threads'], 'idleCpuMs': lib.proc()['cpuMs'] - s['cpuMs'], 'idleS': idle}))
