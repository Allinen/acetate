# Made from the server's source shapes (`extensions/*/extension.toml`): don't edit.
# `cargo test` checks it's up to date; `ACETATE_WRITE_PYTHON_SHAPES=1 cargo test python_shapes`
# makes it again.

from dataclasses import dataclass
from typing import ClassVar

from ._source import Field, Shape, ShapedSource

SHAPES: dict[tuple[str, str], Shape] = {
    ("soundcloud", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=False),
        "song_uids": Field("strs", required=False),
        "song_permalinks": Field("strs", required=False),
        "song_descriptions": Field("strs", required=False),
        "release_dates": Field("strs", required=False),
        "created_at": Field("strs", required=False),
        "song_uid": Field("str", required=False),
        "song_permalink": Field("str", required=False),
        "song_description": Field("str", required=False),
        "uploader_id": Field("int", required=False),
    }),
    ("soundcloud", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("int", required=False),
        "album_permalinks": Field("strs", required=False),
        "release_dates": Field("strs", required=False),
        "album_permalink": Field("str", required=False),
    }),
    ("soundcloud", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("int", required=False),
        "artist_permalinks": Field("strs", required=False),
        "artist_permalink": Field("str", required=False),
    }),
    ("soundcloud", "cover"): Shape(id_field="artwork_id", fields={
        "artwork_id": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("netease", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=True),
        "song_index": Field("int", required=False),
    }),
    ("netease", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("int", required=True),
    }),
    ("netease", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("int", required=True),
    }),
    ("netease", "cover"): Shape(id_field="pic_id", fields={
        "pic_id": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("qq", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=False),
        "song_mid": Field("str", required=False),
        "song_index": Field("int", required=False),
    }),
    ("qq", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("int", required=False),
        "album_mid": Field("str", required=False),
    }),
    ("qq", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("int", required=False),
        "artist_mid": Field("str", required=False),
    }),
    ("qq", "cover"): Shape(id_field="album_mid", fields={
        "album_mid": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("kuwo", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=False),
        "song_index": Field("int", required=False),
    }),
    ("kuwo", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("int", required=True),
    }),
    ("kuwo", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("int", required=True),
    }),
    ("kuwo", "cover"): Shape(id_field="pic_id", fields={
        "pic_id": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("youtube", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("str", required=True),
        "song_description": Field("str", required=False),
        "song_release_date": Field("str", required=False),
    }),
    ("youtube", "artist"): Shape(id_field="channel", fields={
        "channel": Field("str", required=True),
    }),
    ("youtube", "cover"): Shape(id_field="song_id", fields={
        "song_id": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("spotify", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("str", required=True),
        "isrc": Field("str", required=False),
    }),
    ("spotify", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("str", required=True),
        "upc": Field("str", required=False),
    }),
    ("spotify", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("str", required=True),
    }),
    ("spotify", "cover"): Shape(id_field="image_id", fields={
        "image_id": Field("str", required=True),
        "url": Field("str", required=False),
    }),
    ("vk", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("str", required=True),
        "song_upload_date": Field("str", required=False),
    }),
    ("vk", "cover"): Shape(id_field="photo_id", fields={
        "photo_id": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("bandcamp", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=True),
        "url": Field("str", required=False),
        "album_id": Field("int", required=False),
        "band_id": Field("int", required=False),
        "release_date": Field("str", required=False),
    }),
    ("bandcamp", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("int", required=True),
        "url": Field("str", required=False),
        "band_id": Field("int", required=False),
        "release_date": Field("str", required=False),
    }),
    ("bandcamp", "artist"): Shape(id_field="band_id", fields={
        "band_id": Field("int", required=True),
        "url": Field("str", required=False),
        "subdomain": Field("str", required=False),
    }),
    ("bandcamp", "cover"): Shape(id_field="art_id", fields={
        "art_id": Field("int", required=False),
        "url": Field("str", required=False),
    }),
    ("qobuz", "track"): Shape(id_field="song_id", fields={
        "song_id": Field("int", required=True),
        "isrc": Field("str", required=False),
        "album_id": Field("str", required=False),
        "release_date": Field("str", required=False),
    }),
    ("qobuz", "album"): Shape(id_field="album_id", fields={
        "album_id": Field("str", required=True),
    }),
    ("qobuz", "artist"): Shape(id_field="artist_id", fields={
        "artist_id": Field("int", required=True),
    }),
    ("custom", "track"): Shape(id_field=None, fields={
        "label": Field("str", required=True),
        "description": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("custom", "album"): Shape(id_field=None, fields={
        "label": Field("str", required=True),
        "description": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("custom", "artist"): Shape(id_field=None, fields={
        "label": Field("str", required=True),
        "description": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("custom", "cover"): Shape(id_field=None, fields={
        "label": Field("str", required=True),
        "description": Field("str", required=False),
        "url": Field("str", required=False),
    }),
    ("unknown", "track"): Shape(id_field=None, fields={
        "description": Field("str", required=False),
    }),
    ("unknown", "album"): Shape(id_field=None, fields={
        "description": Field("str", required=False),
    }),
    ("unknown", "artist"): Shape(id_field=None, fields={
        "description": Field("str", required=False),
    }),
    ("unknown", "cover"): Shape(id_field=None, fields={
        "description": Field("str", required=False),
    }),
}


@dataclass(frozen=True, kw_only=True)
class SoundCloudTrack(ShapedSource):
    """A track's source on soundcloud. Its id: `song_id`."""

    platform: ClassVar[str] = "soundcloud"
    kind: ClassVar[str] = "track"
    song_id: int | None = None
    song_uids: list[str] | None = None
    song_permalinks: list[str] | None = None
    song_descriptions: list[str] | None = None
    release_dates: list[str] | None = None
    created_at: list[str] | None = None
    song_uid: str | None = None
    song_permalink: str | None = None
    song_description: str | None = None
    uploader_id: int | None = None


@dataclass(frozen=True, kw_only=True)
class SoundCloudAlbum(ShapedSource):
    """A album's source on soundcloud. Its id: `album_id`."""

    platform: ClassVar[str] = "soundcloud"
    kind: ClassVar[str] = "album"
    album_id: int | None = None
    album_permalinks: list[str] | None = None
    release_dates: list[str] | None = None
    album_permalink: str | None = None


@dataclass(frozen=True, kw_only=True)
class SoundCloudArtist(ShapedSource):
    """A artist's source on soundcloud. Its id: `artist_id`."""

    platform: ClassVar[str] = "soundcloud"
    kind: ClassVar[str] = "artist"
    artist_id: int | None = None
    artist_permalinks: list[str] | None = None
    artist_permalink: str | None = None


@dataclass(frozen=True, kw_only=True)
class SoundCloudCover(ShapedSource):
    """A cover's source on soundcloud. Its id: `artwork_id`."""

    platform: ClassVar[str] = "soundcloud"
    kind: ClassVar[str] = "cover"
    artwork_id: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class NetEaseTrack(ShapedSource):
    """A track's source on netease. Its id: `song_id`."""

    platform: ClassVar[str] = "netease"
    kind: ClassVar[str] = "track"
    song_id: int
    song_index: int | None = None


@dataclass(frozen=True, kw_only=True)
class NetEaseAlbum(ShapedSource):
    """A album's source on netease. Its id: `album_id`."""

    platform: ClassVar[str] = "netease"
    kind: ClassVar[str] = "album"
    album_id: int


@dataclass(frozen=True, kw_only=True)
class NetEaseArtist(ShapedSource):
    """A artist's source on netease. Its id: `artist_id`."""

    platform: ClassVar[str] = "netease"
    kind: ClassVar[str] = "artist"
    artist_id: int


@dataclass(frozen=True, kw_only=True)
class NetEaseCover(ShapedSource):
    """A cover's source on netease. Its id: `pic_id`."""

    platform: ClassVar[str] = "netease"
    kind: ClassVar[str] = "cover"
    pic_id: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class QQTrack(ShapedSource):
    """A track's source on qq. Its id: `song_id`."""

    platform: ClassVar[str] = "qq"
    kind: ClassVar[str] = "track"
    song_id: int | None = None
    song_mid: str | None = None
    song_index: int | None = None


@dataclass(frozen=True, kw_only=True)
class QQAlbum(ShapedSource):
    """A album's source on qq. Its id: `album_id`."""

    platform: ClassVar[str] = "qq"
    kind: ClassVar[str] = "album"
    album_id: int | None = None
    album_mid: str | None = None


@dataclass(frozen=True, kw_only=True)
class QQArtist(ShapedSource):
    """A artist's source on qq. Its id: `artist_id`."""

    platform: ClassVar[str] = "qq"
    kind: ClassVar[str] = "artist"
    artist_id: int | None = None
    artist_mid: str | None = None


@dataclass(frozen=True, kw_only=True)
class QQCover(ShapedSource):
    """A cover's source on qq. Its id: `album_mid`."""

    platform: ClassVar[str] = "qq"
    kind: ClassVar[str] = "cover"
    album_mid: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class KuwoTrack(ShapedSource):
    """A track's source on kuwo. Its id: `song_id`."""

    platform: ClassVar[str] = "kuwo"
    kind: ClassVar[str] = "track"
    song_id: int | None = None
    song_index: int | None = None


@dataclass(frozen=True, kw_only=True)
class KuwoAlbum(ShapedSource):
    """A album's source on kuwo. Its id: `album_id`."""

    platform: ClassVar[str] = "kuwo"
    kind: ClassVar[str] = "album"
    album_id: int


@dataclass(frozen=True, kw_only=True)
class KuwoArtist(ShapedSource):
    """A artist's source on kuwo. Its id: `artist_id`."""

    platform: ClassVar[str] = "kuwo"
    kind: ClassVar[str] = "artist"
    artist_id: int


@dataclass(frozen=True, kw_only=True)
class KuwoCover(ShapedSource):
    """A cover's source on kuwo. Its id: `pic_id`."""

    platform: ClassVar[str] = "kuwo"
    kind: ClassVar[str] = "cover"
    pic_id: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class YouTubeTrack(ShapedSource):
    """A track's source on youtube. Its id: `song_id`."""

    platform: ClassVar[str] = "youtube"
    kind: ClassVar[str] = "track"
    song_id: str
    song_description: str | None = None
    song_release_date: str | None = None


@dataclass(frozen=True, kw_only=True)
class YouTubeArtist(ShapedSource):
    """A artist's source on youtube. Its id: `channel`."""

    platform: ClassVar[str] = "youtube"
    kind: ClassVar[str] = "artist"
    channel: str


@dataclass(frozen=True, kw_only=True)
class YouTubeCover(ShapedSource):
    """A cover's source on youtube. Its id: `song_id`."""

    platform: ClassVar[str] = "youtube"
    kind: ClassVar[str] = "cover"
    song_id: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class SpotifyTrack(ShapedSource):
    """A track's source on spotify. Its id: `song_id`."""

    platform: ClassVar[str] = "spotify"
    kind: ClassVar[str] = "track"
    song_id: str
    isrc: str | None = None


@dataclass(frozen=True, kw_only=True)
class SpotifyAlbum(ShapedSource):
    """A album's source on spotify. Its id: `album_id`."""

    platform: ClassVar[str] = "spotify"
    kind: ClassVar[str] = "album"
    album_id: str
    upc: str | None = None


@dataclass(frozen=True, kw_only=True)
class SpotifyArtist(ShapedSource):
    """A artist's source on spotify. Its id: `artist_id`."""

    platform: ClassVar[str] = "spotify"
    kind: ClassVar[str] = "artist"
    artist_id: str


@dataclass(frozen=True, kw_only=True)
class SpotifyCover(ShapedSource):
    """A cover's source on spotify. Its id: `image_id`."""

    platform: ClassVar[str] = "spotify"
    kind: ClassVar[str] = "cover"
    image_id: str
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class VkTrack(ShapedSource):
    """A track's source on vk. Its id: `song_id`."""

    platform: ClassVar[str] = "vk"
    kind: ClassVar[str] = "track"
    song_id: str
    song_upload_date: str | None = None


@dataclass(frozen=True, kw_only=True)
class VkCover(ShapedSource):
    """A cover's source on vk. Its id: `photo_id`."""

    platform: ClassVar[str] = "vk"
    kind: ClassVar[str] = "cover"
    photo_id: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class BandcampTrack(ShapedSource):
    """A track's source on bandcamp. Its id: `song_id`."""

    platform: ClassVar[str] = "bandcamp"
    kind: ClassVar[str] = "track"
    song_id: int
    url: str | None = None
    album_id: int | None = None
    band_id: int | None = None
    release_date: str | None = None


@dataclass(frozen=True, kw_only=True)
class BandcampAlbum(ShapedSource):
    """A album's source on bandcamp. Its id: `album_id`."""

    platform: ClassVar[str] = "bandcamp"
    kind: ClassVar[str] = "album"
    album_id: int
    url: str | None = None
    band_id: int | None = None
    release_date: str | None = None


@dataclass(frozen=True, kw_only=True)
class BandcampArtist(ShapedSource):
    """A artist's source on bandcamp. Its id: `band_id`."""

    platform: ClassVar[str] = "bandcamp"
    kind: ClassVar[str] = "artist"
    band_id: int
    url: str | None = None
    subdomain: str | None = None


@dataclass(frozen=True, kw_only=True)
class BandcampCover(ShapedSource):
    """A cover's source on bandcamp. Its id: `art_id`."""

    platform: ClassVar[str] = "bandcamp"
    kind: ClassVar[str] = "cover"
    art_id: int | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class QobuzTrack(ShapedSource):
    """A track's source on qobuz. Its id: `song_id`."""

    platform: ClassVar[str] = "qobuz"
    kind: ClassVar[str] = "track"
    song_id: int
    isrc: str | None = None
    album_id: str | None = None
    release_date: str | None = None


@dataclass(frozen=True, kw_only=True)
class QobuzAlbum(ShapedSource):
    """A album's source on qobuz. Its id: `album_id`."""

    platform: ClassVar[str] = "qobuz"
    kind: ClassVar[str] = "album"
    album_id: str


@dataclass(frozen=True, kw_only=True)
class QobuzArtist(ShapedSource):
    """A artist's source on qobuz. Its id: `artist_id`."""

    platform: ClassVar[str] = "qobuz"
    kind: ClassVar[str] = "artist"
    artist_id: int


@dataclass(frozen=True, kw_only=True)
class CustomTrack(ShapedSource):
    """A track's source on custom. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "custom"
    kind: ClassVar[str] = "track"
    label: str
    description: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class CustomAlbum(ShapedSource):
    """A album's source on custom. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "custom"
    kind: ClassVar[str] = "album"
    label: str
    description: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class CustomArtist(ShapedSource):
    """A artist's source on custom. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "custom"
    kind: ClassVar[str] = "artist"
    label: str
    description: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class CustomCover(ShapedSource):
    """A cover's source on custom. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "custom"
    kind: ClassVar[str] = "cover"
    label: str
    description: str | None = None
    url: str | None = None


@dataclass(frozen=True, kw_only=True)
class UnknownTrack(ShapedSource):
    """A track's source on unknown. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "unknown"
    kind: ClassVar[str] = "track"
    description: str | None = None


@dataclass(frozen=True, kw_only=True)
class UnknownAlbum(ShapedSource):
    """A album's source on unknown. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "unknown"
    kind: ClassVar[str] = "album"
    description: str | None = None


@dataclass(frozen=True, kw_only=True)
class UnknownArtist(ShapedSource):
    """A artist's source on unknown. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "unknown"
    kind: ClassVar[str] = "artist"
    description: str | None = None


@dataclass(frozen=True, kw_only=True)
class UnknownCover(ShapedSource):
    """A cover's source on unknown. Its id: none: sources with the same data are the same."""

    platform: ClassVar[str] = "unknown"
    kind: ClassVar[str] = "cover"
    description: str | None = None


__all__ = [
    "SoundCloudTrack",
    "SoundCloudAlbum",
    "SoundCloudArtist",
    "SoundCloudCover",
    "NetEaseTrack",
    "NetEaseAlbum",
    "NetEaseArtist",
    "NetEaseCover",
    "QQTrack",
    "QQAlbum",
    "QQArtist",
    "QQCover",
    "KuwoTrack",
    "KuwoAlbum",
    "KuwoArtist",
    "KuwoCover",
    "YouTubeTrack",
    "YouTubeArtist",
    "YouTubeCover",
    "SpotifyTrack",
    "SpotifyAlbum",
    "SpotifyArtist",
    "SpotifyCover",
    "VkTrack",
    "VkCover",
    "BandcampTrack",
    "BandcampAlbum",
    "BandcampArtist",
    "BandcampCover",
    "QobuzTrack",
    "QobuzAlbum",
    "QobuzArtist",
    "CustomTrack",
    "CustomAlbum",
    "CustomArtist",
    "CustomCover",
    "UnknownTrack",
    "UnknownAlbum",
    "UnknownArtist",
    "UnknownCover",
]
