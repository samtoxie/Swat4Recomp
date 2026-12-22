"""Asks a running dedicated server for its status over the GameSpy query protocol."""
import socket, sys, time
end = time.time() + float(sys.argv[1])
while time.time() < end:
    for port in (10481, 10482, 10483):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(0.5)
        try:
            s.sendto(b"\\status\\", ("127.0.0.1", port))
            data = s.recv(4096)
            print(f"reply from port {port}, {len(data)} bytes:", data.decode("latin1")); sys.exit(0)
        except OSError: pass
        finally: s.close()
    time.sleep(0.3)
sys.exit("no reply")
