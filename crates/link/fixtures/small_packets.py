"""Sends like the iPhone's sound: 200 bytes every 10 ms for 5 s, with Nagle's algorithm on."""
import socket, threading, time

listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("0.0.0.0", 5599))
listener.listen(1)
while True:
    peer, _ = listener.accept()

    def drain(s=peer):
        try:
            while s.recv(4096):
                pass
        except OSError:
            pass

    threading.Thread(target=drain, daemon=True).start()
    due = time.perf_counter()
    try:
        for _ in range(500):
            peer.sendall(b"x" * 200)
            due += 0.01
            time.sleep(max(0, due - time.perf_counter()))
    except OSError:
        pass
    peer.close()
