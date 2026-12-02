"""Tests without a server (a stand-in answers). `python -m unittest` in clients/python.

A real server: see test_server.py.
"""

import asyncio
import email.parser
import email.policy
import gzip
import http.server
import json
import os
import socket
import tempfile
import threading
import unittest
from datetime import datetime, timezone

from acetate_ingest import (
    Acetate,
    AsyncAcetate,
    Album,
    AlbumHint,
    ArtistHint,
    CantConnect,
    Credit,
    CustomTrack,
    Description,
    Given,
    InvalidDescription,
    Lyrics,
    Metadata,
    NetEaseAlbum,
    NetEaseArtist,
    NetEaseTrack,
    NotLoggedIn,
    RawSource,
    ServerError,
    SoundCloudTrack,
    TooLarge,
    TrackHint,
    UploadQuotaExceeded,
)


class ExtensionsOfYourOwn(unittest.TestCase):
    def test_a_platform_the_library_does_not_ship_is_known_once_its_shapes_are(self):
        from acetate_ingest import SHAPES, load_extension_files

        with self.assertRaises(InvalidDescription):
            RawSource("beats", "track", {"track_id": 1})
        with tempfile.TemporaryDirectory() as folder:
            os.makedirs(os.path.join(folder, "beats"))
            with open(os.path.join(folder, "beats", "extension.toml"), "w") as f:
                f.write('[extension]\nname = "beats"\ntitle = "Beats"\napi = 1\n[[shape]]\nkind = "track"\nid = "track_id"\nfields = [{ name = "track_id", type = "int", required = true }]\n')
            try:
                self.assertEqual(load_extension_files(folder), ["beats"])
                self.assertEqual(RawSource("beats", "track", {"track_id": 1}).to_json()["platform"], "beats")
                with self.assertRaises(InvalidDescription):
                    RawSource("beats", "track", {"track_id": "x"})
            finally:
                SHAPES.pop(("beats", "track"), None)


class Sources(unittest.TestCase):
    def test_typed_sources_check_their_fields(self):
        self.assertEqual(NetEaseTrack(song_id=5).to_json(), {"platform": "netease", "data": {"song_id": 5}})
        with self.assertRaises(TypeError):
            NetEaseTrack()  # a required field: a TypeError, as for any missing argument
        with self.assertRaisesRegex(InvalidDescription, "`song_id` is required"):
            NetEaseTrack(song_id=None)
        with self.assertRaisesRegex(InvalidDescription, "must be an integer"):
            NetEaseTrack(song_id="5")
        with self.assertRaisesRegex(InvalidDescription, "must be an integer"):
            NetEaseTrack(song_id=True)
        with self.assertRaisesRegex(InvalidDescription, "a list of strings"):
            SoundCloudTrack(song_permalinks="a/b")

    def test_lists_and_optional_fields(self):
        source = SoundCloudTrack(song_id=1, song_permalinks=("a/b", "a/c"))
        self.assertEqual(source.data(), {"song_id": 1, "song_permalinks": ["a/b", "a/c"]})

    def test_captured_at_and_source_id(self):
        at = datetime(2023, 5, 1, 12, 0, tzinfo=timezone.utc)
        source = CustomTrack(label="discord", captured_at=at, source_id="0192f000-0000-7000-8000-000000000000")
        self.assertEqual(source.to_json()["captured_at"], "2023-05-01T12:00:00Z")
        with self.assertRaisesRegex(InvalidDescription, "time zone"):
            CustomTrack(label="x", captured_at=datetime(2023, 5, 1)).to_json()
        with self.assertRaisesRegex(InvalidDescription, "isn't an id"):
            CustomTrack(label="x", source_id="nope").to_json()

    def test_raw_sources_are_checked_the_same(self):
        self.assertEqual(RawSource("netease", "artist", {"artist_id": 3}).data(), {"artist_id": 3})
        with self.assertRaisesRegex(InvalidDescription, "unknown field `song_idd`"):
            RawSource("netease", "track", {"song_idd": 3})
        with self.assertRaisesRegex(InvalidDescription, "no data shape"):
            RawSource("myspace", "track", {})
        with self.assertRaisesRegex(InvalidDescription, "no data shape"):
            RawSource("youtube", "album", {})


class Descriptions(unittest.TestCase):
    def test_what_goes_where(self):
        description = Description(
            origin=NetEaseTrack(song_id=1),
            artists=[ArtistHint("Ravel.", sources=[NetEaseArtist(artist_id=2)])],
            album=AlbumHint(sources=[NetEaseAlbum(album_id=3)], covers=[b"front", b"back"], track_number=4),
            track=TrackHint(covers=[b"track"], original_filename="song final.wav"),
            given=Given(title="Song", title_from="the file name"),
            flag="  ",
        )
        names = iter(["a", "b", "c"])
        body = description.to_json(lambda image: next(names))
        self.assertEqual(body["origin"], {"platform": "netease", "data": {"song_id": 1}})
        self.assertEqual(body["artists"], [{"name": "Ravel.", "sources": [{"platform": "netease", "data": {"artist_id": 2}}]}])
        self.assertEqual(body["track"]["covers"], ["a"])
        self.assertEqual(body["album"]["covers"], ["b", "c"])
        self.assertEqual(body["album"]["track_number"], 4)
        self.assertEqual(body["track"]["original_filename"], "song final.wav")
        self.assertEqual(body["given"]["title_from"], "the file name")
        self.assertNotIn("flag", body, "an empty note is none")

    def test_the_wrong_kind_of_source(self):
        with self.assertRaisesRegex(InvalidDescription, "a netease artist source where a track source goes"):
            Description(origin=NetEaseArtist(artist_id=1)).check()
        with self.assertRaisesRegex(InvalidDescription, "album.sources"):
            Description(origin=NetEaseTrack(song_id=1), album=AlbumHint(sources=[NetEaseTrack(song_id=1)])).check()
        with self.assertRaisesRegex(InvalidDescription, "isn't a source"):
            Description(origin={"platform": "netease", "data": {"song_id": 1}}).check()

    def test_other_mistakes(self):
        origin = NetEaseTrack(song_id=1)
        with self.assertRaisesRegex(InvalidDescription, "listed twice"):
            Description(origin=origin, artists=[ArtistHint("A"), ArtistHint("A")]).check()
        with self.assertRaisesRegex(InvalidDescription, "restrict_to"):
            Description(origin=origin, restrict_to=["friends"]).check()
        with self.assertRaisesRegex(InvalidDescription, "track number"):
            Description(origin=origin, album=AlbumHint(track_number=-1)).check()
        with self.assertRaisesRegex(InvalidDescription, "no such file"):
            Description(origin=origin, track=TrackHint(covers=["/nowhere/cover.jpg"])).check()


class AllGiven(unittest.TestCase):
    """With `metadata`: everything from the description, nothing from the tags."""

    def metadata(self, **changes):
        fields = dict(
            title="Real Title",
            credits=[
                Credit("Real Artist", sources=[NetEaseArtist(artist_id=77)]),
                Credit("Guest", "featured"),
                Credit("Real Artist", "producer"),
            ],
            release_date="2020-01-01",
            album=Album(title="Real EP", kind="ep", track_number=3, sources=[NetEaseAlbum(album_id=88)], covers=[b"front"]),
            lyrics=[Lyrics("[00:01.00] line", official=True, language="en")],
        )
        fields.update(changes)
        return Metadata(**fields)

    def test_what_goes_where(self):
        body = Description(origin=NetEaseTrack(song_id=1), metadata=self.metadata()).to_json(lambda image: "front")
        metadata = body["metadata"]
        self.assertEqual([(c["name"], c["role"]) for c in metadata["credits"]],
                         [("Real Artist", "primary"), ("Guest", "featured"), ("Real Artist", "producer")])
        self.assertEqual(metadata["credits"][0]["sources"], [{"platform": "netease", "data": {"artist_id": 77}}])
        self.assertEqual(metadata["album"]["covers"], ["front"])
        self.assertEqual(metadata["album"]["kind"], "ep")
        self.assertEqual(metadata["lyrics"], [{"body": "[00:01.00] line", "official": True, "language": "en"}])

    def test_mistakes(self):
        origin = NetEaseTrack(song_id=1)
        with self.assertRaisesRegex(InvalidDescription, "at least one primary"):
            Description(origin=origin, metadata=self.metadata(credits=[Credit("A", "featured")])).check()
        with self.assertRaisesRegex(InvalidDescription, "credited twice as primary"):
            Description(origin=origin, metadata=self.metadata(credits=[Credit("A"), Credit("A")])).check()
        # Two artists with one name, told apart by their ids: fine, even in the same role.
        ids = ["0192f000-0000-7000-8000-000000000001", "0192f000-0000-7000-8000-000000000002"]
        Description(origin=origin, metadata=self.metadata(credits=[Credit("A", id=ids[0]), Credit("A", id=ids[1])])).check()
        Description(origin=origin, metadata=self.metadata(credits=[
            Credit("A", sources=[NetEaseArtist(artist_id=1)]), Credit("A", sources=[NetEaseArtist(artist_id=2)]),
        ])).check()
        with self.assertRaisesRegex(InvalidDescription, "credited twice"):
            Description(origin=origin, metadata=self.metadata(credits=[
                Credit("A", sources=[NetEaseArtist(artist_id=1)]), Credit("A"),
            ])).check()
        with self.assertRaisesRegex(InvalidDescription, "`artists` isn't used with `metadata`"):
            Description(origin=origin, metadata=self.metadata(), artists=[ArtistHint("A")]).check()
        with self.assertRaisesRegex(InvalidDescription, "`track.release_date` isn't used"):
            Description(origin=origin, metadata=self.metadata(), track=TrackHint(release_date="2020")).check()
        with self.assertRaisesRegex(InvalidDescription, "metadata.title is empty"):
            Description(origin=origin, metadata=self.metadata(title=" ")).check()
        with self.assertRaisesRegex(InvalidDescription, "track source where an artist source goes"):
            Description(origin=origin, metadata=self.metadata(credits=[Credit("A", sources=[NetEaseTrack(song_id=1)])])).check()


class StandIn(http.server.BaseHTTPRequestHandler):
    """Answers like Acetate would; keeps what it got."""

    answer = (200, {}, {})
    #: Answers for the next requests, in turn, before `answer`.
    answers = []
    got = []

    def do_POST(self):
        length = int(self.headers["Content-Length"])
        StandIn.got.append((self.path, dict(self.headers), self.rfile.read(length)))
        self.reply()

    def do_GET(self):
        StandIn.got.append((self.path, dict(self.headers), b""))
        self.reply()

    def reply(self):
        status, headers, body = StandIn.answers.pop(0) if StandIn.answers else StandIn.answer
        data = json.dumps(body).encode()
        if headers.get("Content-Encoding") == "gzip":
            data = gzip.compress(data)
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


class Sending(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StandIn)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.url = f"http://127.0.0.1:{cls.server.server_port}"

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def setUp(self):
        StandIn.got.clear()
        StandIn.answers.clear()

    def test_a_file_its_description_and_covers(self):
        StandIn.answer = (200, {}, {
            "status": "created", "track_id": "t1", "dry_run": True, "same_song_as": [],
            "artists": [{"name": "Ravel.", "id": "a1", "matched_by": "platform_id"}],
            "album": {"name": "Album", "id": "b1", "matched_by": "created"},
            "album_covers_added": 1, "warnings": ["w"], "added": [], "collectives": [],
        })
        with tempfile.TemporaryDirectory() as folder:
            audio = os.path.join(folder, "Ravel. - Song.flac")
            with open(audio, "wb") as f:
                f.write(b"fLaC" + os.urandom(3 * 1024 * 1024))  # more than one chunk
            cover = os.path.join(folder, "cover.jpg")
            with open(cover, "wb") as f:
                f.write(b"\xff\xd8jpeg")
            report = Acetate(self.url, "tok").ingest(
                audio,
                Description(origin=NetEaseTrack(song_id=1), album=AlbumHint(covers=[cover])),
                tags_file=b"tagged",
                dry_run=True,
            )
            with open(audio, "rb") as f:
                sent_audio = f.read()

        self.assertTrue(report.created and report.dry_run)
        self.assertEqual(report.album.matched_by, "created")
        self.assertIn("would create t1", report.summary())
        path, headers, body = StandIn.got[0]
        self.assertEqual(path, "/api/ingest?dry_run=true")
        self.assertEqual(headers["Authorization"], "Bearer tok")
        # The body as a multipart parser reads it.
        message = email.parser.BytesParser(policy=email.policy.HTTP).parsebytes(
            b"Content-Type: " + headers["Content-Type"].encode() + b"\r\n\r\n" + body
        )
        parts = {p.get_param("name", header="content-disposition"): p for p in message.iter_parts()}
        self.assertEqual(list(parts), ["description", "file", "tags_file", "image-0"])
        description = json.loads(parts["description"].get_content())
        self.assertEqual(description["album"]["covers"], ["image-0"])
        self.assertEqual(parts["file"].get_filename(), "Ravel. - Song.flac")
        self.assertEqual(parts["file"].get_content(), sent_audio)
        self.assertEqual(parts["tags_file"].get_content(), b"tagged")
        self.assertEqual(parts["image-0"].get_content(), b"\xff\xd8jpeg")

    def test_the_catalog_comes_compressed_its_rows_as_dicts(self):
        StandIn.answer = (200, {"Content-Encoding": "gzip"}, {
            "format": 12, "version": "7", "delta": False,
            "tracks": {"columns": ["id", "title", "platforms"], "rows": [["t1", "Song", ["custom"]], ["t2", "Other", []]]},
            "issues": {"columns": ["track_id", "flags"], "rows": [["t1", [["f1", "weak_source"]]]]},
            "playlists": [],
        })
        for catalog in (Acetate(self.url, "tok").catalog(), asyncio.run(AsyncAcetate(self.url, "tok").catalog())):
            self.assertEqual(catalog["tracks"], [{"id": "t1", "title": "Song", "platforms": ["custom"]}, {"id": "t2", "title": "Other", "platforms": []}])
            self.assertEqual(catalog["issues"], [{"track_id": "t1", "flags": [["f1", "weak_source"]]}])
            self.assertEqual((catalog["version"], catalog["playlists"]), ("7", []))
        path, headers, _ = StandIn.got[0]
        self.assertEqual((path, headers["Accept-Encoding"]), ("/api/catalog", "gzip"))

    def test_proposals_adopt_in_batches(self):
        StandIn.answer = (200, {}, {"adopted": ["a"], "stale": [], "refused": [{"flag_id": "r", "message": "no"}], "missing": []})
        done = Acetate(self.url, "tok").adopt_many([f"f{n}" for n in range(600)], preview=True)
        self.assertEqual(done, {"adopted": ["a", "a"], "stale": [], "refused": [{"flag_id": "r", "message": "no"}] * 2, "missing": []})
        sent = [json.loads(body) for _, _, body in StandIn.got]
        self.assertEqual([len(b["flag_ids"]) for b in sent], [500, 100])
        self.assertTrue(all(b["preview"] for b in sent))
        self.assertEqual({path for path, _, _ in StandIn.got}, {"/api/review/adopt"})

    def test_artist_and_account_proposals_adopt_in_batches(self):
        StandIn.answer = (200, {}, {"adopted": [{"id": "a"}], "stale": [], "refused": [], "missing": []})
        done = Acetate(self.url, "tok").adopt_proposals([f"p{n}" for n in range(600)], preview=True)
        self.assertEqual(done["adopted"], [{"id": "a"}] * 2)
        sent = [json.loads(body) for _, _, body in StandIn.got]
        self.assertEqual([len(b["ids"]) for b in sent], [500, 100])
        self.assertEqual({path for path, _, _ in StandIn.got}, {"/api/proposals/adopt"})

    def test_an_artist_and_all_its_tracks(self):
        StandIn.answer = (200, {}, {"id": "a1", "name": "kynlary", "sources": [{"platform": "soundcloud", "external_id": "1"}]})
        for acetate in (Acetate(self.url, "tok"), AsyncAcetate(self.url, "tok")):
            artist = acetate.artist("a1")
            artist = asyncio.run(artist) if asyncio.iscoroutine(artist) else artist
            self.assertEqual(artist["sources"][0]["external_id"], "1")
        self.assertEqual({path for path, _, _ in StandIn.got}, {"/api/artists/a1"})

        StandIn.got.clear()
        full = [{"id": f"t{n:04}"} for n in range(500)]
        StandIn.answers = [(200, {}, full), (200, {}, [{"id": "last"}])]
        tracks = Acetate(self.url, "tok").artist_tracks("a1")
        self.assertEqual(len(tracks), 501)
        self.assertEqual([path for path, _, _ in StandIn.got],
                         ["/api/artists/a1/tracks?limit=500", "/api/artists/a1/tracks?before=t0499&limit=500"])

    def test_proposals_are_all_fetched_page_by_page(self):
        full = [{"id": f"p{n:04}", "kind": "artist"} for n in range(1000)]
        for acetate, call in ((Acetate(self.url, "tok"), lambda a, **kw: a.proposals(**kw)), (AsyncAcetate(self.url, "tok"), lambda a, **kw: asyncio.run(a.proposals(**kw)))):
            StandIn.got.clear()
            StandIn.answers = [(200, {}, full), (200, {}, [{"id": "last", "kind": "account"}])]
            listed = call(acetate, kind="artist", resolved=True)
            self.assertEqual(len(listed), 1001)
            self.assertEqual([path for path, _, _ in StandIn.got],
                             ["/api/proposals?kind=artist&resolved=true&limit=1000", "/api/proposals?kind=artist&resolved=true&before=p0999&limit=1000"])

    def test_the_old_per_kind_methods_ask_for_their_kind(self):
        StandIn.answer = (200, {}, [])
        acetate = Acetate(self.url, "tok")
        acetate.account_proposals(artist_id="a1", platform="soundcloud", account="5")
        acetate.artist_proposals()
        acetate.lost_song_proposals(lost_song_id="l1", artist_id="a1")
        self.assertEqual([path for path, _, _ in StandIn.got], [
            "/api/proposals?kind=account&artist=a1&platform=soundcloud&account=5&limit=1000",
            "/api/proposals?kind=artist&limit=1000",
            "/api/proposals?kind=lost_song&artist=a1&lost_song=l1&limit=1000",
        ])

    def test_a_proposal_is_sent_with_its_kind_and_subject(self):
        StandIn.answer = (200, {}, {"added": True, "preview": False})
        acetate = Acetate(self.url, "tok")
        acetate.propose_artist("a1", {"key": "k"})
        asyncio.run(AsyncAcetate(self.url, "tok").propose_account(None, {"key": "g"}, preview=True))
        acetate.propose_lost_song("l1", {"key": "l"})
        sent = [(path, json.loads(body)) for path, _, body in StandIn.got]
        self.assertEqual(sent, [
            ("/api/proposals", {"kind": "artist", "on": "a1", "proposal": {"key": "k"}, "preview": False}),
            ("/api/proposals", {"kind": "account", "on": None, "proposal": {"key": "g"}, "preview": True}),
            ("/api/proposals", {"kind": "lost_song", "on": "l1", "proposal": {"key": "l"}, "preview": False}),
        ])

    def test_who_has_these_accounts(self):
        StandIn.answer = (200, {}, [{"kind": "artist", "id": "a1", "name": "kynlary", "account": "1"}])
        found = asyncio.run(AsyncAcetate(self.url, "tok").accounts("soundcloud", [1, 2]))
        self.assertEqual(found[0]["id"], "a1")
        path, _, body = StandIn.got[0]
        self.assertEqual((path, json.loads(body)), ("/api/sources/accounts", {"platform": "soundcloud", "ids": ["1", "2"]}))
        found = Acetate(self.url, "tok").accounts("soundcloud")
        path, _, body = StandIn.got[1]
        self.assertEqual((path, json.loads(body)), ("/api/sources/accounts", {"platform": "soundcloud"}), "all of them")

    def test_bytes_need_a_name(self):
        acetate = Acetate(self.url, "tok")
        with self.assertRaisesRegex(InvalidDescription, "filename="):
            acetate.ingest(b"audio", Description(origin=NetEaseTrack(song_id=1)))
        self.assertEqual(StandIn.got, [], "nothing sent")

    def test_errors_carry_the_servers_message(self):
        acetate = Acetate(self.url, "tok")
        description = Description(origin=NetEaseTrack(song_id=1))
        StandIn.answer = (429, {"Retry-After": "3600"}, {"code": "upload_quota", "message": "Today's uploads are used up."})
        with self.assertRaises(UploadQuotaExceeded) as caught:
            acetate.ingest(b"x", description, filename="a.flac")
        self.assertEqual((caught.exception.retry_after, str(caught.exception)), (3600, "Today's uploads are used up."))
        StandIn.answer = (401, {}, {"code": "unauthorized", "message": "Log in again."})
        with self.assertRaises(NotLoggedIn):
            acetate.ingest(b"x", description, filename="a.flac")
        StandIn.answer = (400, {}, {"code": "rejected", "message": "No title."})
        with self.assertRaises(ServerError) as caught:
            acetate.ingest(b"x", description, filename="a.flac")
        self.assertEqual(caught.exception.code, "rejected")

    def test_a_refusal_before_the_upload_is_read(self):
        # As the server's upload limits do: answer from the headers, close without reading
        # the rest. Sending then breaks (a broken pipe), but the answer is what's raised.
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen()

        def refuse():
            conn, _ = listener.accept()
            conn.recv(65536)
            body = json.dumps({"code": "too_large", "message": "At most 100 MB at a time."}).encode()
            conn.sendall(
                b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\nContent-Length: %d\r\n\r\n%s"
                % (len(body), body)
            )
            conn.shutdown(socket.SHUT_WR)
            conn.close()

        threading.Thread(target=refuse, daemon=True).start()
        url = f"http://127.0.0.1:{listener.getsockname()[1]}"
        try:
            with self.assertRaises(TooLarge) as caught:
                Acetate(url, "tok").ingest(
                    b"x" * 50_000_000, Description(origin=NetEaseTrack(song_id=1)), filename="a.flac"
                )
        finally:
            listener.close()
        self.assertEqual(str(caught.exception), "At most 100 MB at a time.")

    def test_no_server(self):
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        listener.close()
        with self.assertRaises(CantConnect):
            Acetate(f"http://127.0.0.1:{port}", "tok").me()


if __name__ == "__main__":
    unittest.main()
