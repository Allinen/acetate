use super::*;

fn registry() -> Registry {
    Registry::of(vec![
        Manifest::parse(
            r#"
[extension]
name = "tube"
title = "Tube"
api = 3

[[shape]]
kind = "track"
id = "song_id"
fields = [{ name = "song_id", type = "str", required = true }]

[[shape]]
kind = "artist"
id = "channel"
fields = [{ name = "channel", type = "str", required = true }]

[id]
kind = "track"
field = "song_id"
class = "id"
len = 11
filename = true
bare = true

[[link]]
kind = "track"
open = "https://tube.example/watch?v={song_id}"
match = ["https://tube.example/watch?v={song_id}", "https://tu.be/{song_id}", "https://tube.example/shorts/{song_id}"]

[[link]]
kind = "artist"
match = ["https://tube.example/@{channel}", "https://tube.example/channel/{channel}"]
"#,
        )
        .unwrap(),
        Manifest::parse(
            r#"
[extension]
name = "cloud"
title = "Cloud"
api = 3

[[shape]]
kind = "track"
fields = [{ name = "song_permalinks", type = "strs" }]

[[shape]]
kind = "album"
fields = [{ name = "album_permalinks", type = "strs" }]

[[link]]
kind = "track"
comment = true
match = ["https://cloud.example/{user}/{track}"]
set = { song_permalinks = "{user}/{track}" }
captures = { track = { not = ["sets", "likes"] } }

[[link]]
kind = "album"
match = ["https://cloud.example/{user}/sets/{set}"]
set = { album_permalinks = "{user}/sets/{set}" }
"#,
        )
        .unwrap(),
        Manifest::parse(
            r#"
[extension]
name = "cn"
title = "CN"
api = 3

[[shape]]
kind = "track"
id = "song_id"
fields = [{ name = "song_id", type = "int", required = true }]

[[link]]
kind = "track"
match = ["https://music.cn/#/song?id={song_id}", "https://music.cn/song?id={song_id}"]
captures = { song_id = { class = "digits" } }
"#,
        )
        .unwrap(),
        Manifest::parse(
            r#"
[extension]
name = "stores"
title = "Stores"
api = 3

[[link]]
kind = "any"
custom = "shop"
comment = true
hosts = ["shop.example", "shop.page.link"]

[[link]]
kind = "any"
custom = "amazing"
comment = true
hosts = ["amazing.*"]
path_contains = "music"
"#,
        )
        .unwrap(),
    ])
}

fn found(r: &Registry, link: &str, kind: &str) -> Option<(String, Vec<(String, String)>)> {
    r.match_link(link, kind, false).map(|m| (m.platform, m.fields))
}

fn one(platform: &str, field: &str, value: &str) -> Option<(String, Vec<(String, String)>)> {
    Some((platform.into(), vec![(field.into(), value.into())]))
}

#[test]
fn links_are_read_by_their_templates() {
    let r = registry();
    assert_eq!(found(&r, "https://www.tube.example/watch?v=dQw4w9WgXcQ&t=1", "track"), one("tube", "song_id", "dQw4w9WgXcQ"));
    assert_eq!(found(&r, "tu.be/dQw4w9WgXcQ?si=x", "track"), one("tube", "song_id", "dQw4w9WgXcQ"));
    assert_eq!(found(&r, "https://m.tube.example/shorts/abc", "track"), one("tube", "song_id", "abc"));
    assert_eq!(found(&r, "https://tube.example/@someone", "artist"), one("tube", "channel", "someone"));
    assert_eq!(found(&r, "https://tube.example/channel/UCabc", "artist"), one("tube", "channel", "UCabc"));
    // The wrong kind, host or shape of path.
    assert_eq!(found(&r, "https://tube.example/watch?v=x", "artist"), None);
    assert_eq!(found(&r, "https://tube.example/watch", "track"), None);
    assert_eq!(found(&r, "https://other.example/watch?v=x", "track"), None);
    assert_eq!(found(&r, "https://tube.example/watch/more?v=x", "track"), None);
}

#[test]
fn parts_make_other_fields_and_can_be_refused() {
    let r = registry();
    assert_eq!(found(&r, "https://cloud.example/a/b?utm=1", "track"), one("cloud", "song_permalinks", "a/b"));
    assert_eq!(found(&r, "https://cloud.example/a/sets", "track"), None);
    assert_eq!(found(&r, "https://cloud.example/a/likes", "track"), None);
    assert_eq!(found(&r, "https://cloud.example/a/sets/tape", "album"), one("cloud", "album_permalinks", "a/sets/tape"));
    // Only links that count in a comment.
    assert!(r.match_link("https://tube.example/watch?v=x", "track", true).is_none());
    assert!(r.match_link("https://cloud.example/a/b", "track", true).is_some());
}

#[test]
fn fragments_and_classes() {
    let r = registry();
    assert_eq!(found(&r, "https://music.cn/#/song?id=123", "track"), one("cn", "song_id", "123"));
    assert_eq!(found(&r, "https://music.cn/song?id=123", "track"), one("cn", "song_id", "123"));
    assert_eq!(found(&r, "https://music.cn/#/song?id=abc", "track"), None);
    assert_eq!(found(&r, "https://music.cn/#/album?id=1", "track"), None);
}

#[test]
fn stores_are_custom_sources() {
    let r = registry();
    let shop = |url: &str| Some(("custom".to_string(), vec![("label".to_string(), "shop".to_string()), ("url".to_string(), url.to_string())]));
    assert_eq!(found(&r, "https://open.shop.example/track/1", "track"), shop("https://open.shop.example/track/1"));
    assert_eq!(found(&r, "shop.page.link/x", "album"), shop("https://shop.page.link/x"));
    assert_eq!(found(&r, "https://notshop.example/x", "track"), None);
    assert!(found(&r, "https://amazing.com/music/albums/1", "track").is_some());
    assert!(found(&r, "https://amazing.com/books/1", "track").is_none());
}

#[test]
fn ids_pages_and_data() {
    let r = registry();
    assert!(r.id_rule("tube").unwrap().is_id("dQw4w9WgXcQ"));
    assert!(r.id_rule("tube").unwrap().is_id("helloworld1"));
    assert!(!r.id_rule("tube").unwrap().is_id("short"));
    assert_eq!(r.match_bare_id(" dQw4w9WgXcQ ", "track").map(|m| m.platform), Some("tube".to_string()));
    assert_eq!(r.open_url("tube", "track", &serde_json::json!({ "song_id": "abc" })).as_deref(), Some("https://tube.example/watch?v=abc"));
    assert_eq!(r.open_url("tube", "track", &serde_json::json!({})), None);
    assert_eq!(r.data_from_fields("cloud", "track", &[("song_permalinks".into(), "a/b".into())]).unwrap(), serde_json::json!({ "song_permalinks": ["a/b"] }));
    assert!(r.data_from_fields("cn", "track", &[("song_id".into(), "x".into())]).is_err());
}

#[test]
fn a_badly_made_manifest_says_why() {
    let bad = |extra: &str| Manifest::parse(&format!("[extension]\nname = \"x\"\ntitle = \"X\"\napi = 3\n[[shape]]\nkind = \"track\"\nfields = [{{ name = \"a\", type = \"str\" }}]\n{extra}")).unwrap_err();
    assert!(bad("[[link]]\nkind = \"track\"\nmatch = [\"https://x.example/{b}\"]\n").contains("no field"));
    assert!(bad("[[link]]\nkind = \"album\"\nmatch = [\"https://x.example/{a}\"]\n").contains("no album shape"));
    assert!(bad("[[link]]\nkind = \"track\"\n").contains("something to match"));
    assert!(Manifest::parse("[extension]\nname = \"X y\"\ntitle = \"X\"\napi = 3\n").is_err());
    assert!(Manifest::parse("[extension]\nname = \"x\"\ntitle = \"X\"\napi = 3\nsurprise = 1\n").is_err());
}

#[test]
fn a_folder_adds_and_replaces_and_says_what_it_skipped() {
    let dir = std::env::temp_dir().join(format!("acetate-extensions-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |name: &str, text: &str| {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("extension.toml"), text).unwrap();
    };
    write("beats", "[extension]\nname = \"beats\"\ntitle = \"Beats\"\napi = 1\n[[shape]]\nkind = \"track\"\nid = \"track_id\"\nfields = [{ name = \"track_id\", type = \"int\", required = true }]\n");
    write("youtube", "[extension]\nname = \"youtube\"\ntitle = \"My YouTube\"\napi = 1\n");
    write("future", &format!("[extension]\nname = \"future\"\ntitle = \"F\"\napi = {}\n", API + 1));
    write("broken", "[extension]\nname = \"broken\"\n");
    let (registry, problems) = Registry::with_folder(&dir);
    assert!(registry.shape("beats", "track").is_some());
    assert!(registry.shape("youtube", "track").is_none(), "replaced by the folder's");
    assert!(registry.shape("soundcloud", "track").is_some());
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().any(|p| p.contains("needs API")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_built_in_ones_load() {
    let r = Registry::builtin();
    assert!(r.shape("youtube", "track").is_some() && r.shape("custom", "artist").is_some());
    assert!(r.shape("vk", "track").is_some() && r.shape("spotify", "album").is_some());
    assert!(r.shape("qobuz", "track").is_some() && r.shape("qobuz", "album").is_some() && r.shape("qobuz", "artist").is_some());
}

#[test]
fn every_shipped_extension_manifest_is_registered_in_builtin() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions");
    let mut disk: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("extension.toml").is_file())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    disk.sort();
    let mut registered: Vec<String> = BUILTIN.iter().map(|(name, _)| (*name).to_string()).collect();
    registered.sort();
    assert_eq!(disk, registered, "extensions/*/extension.toml must match BUILTIN");
}

#[test]
fn qobuz_links_are_read() {
    let r = Registry::builtin();
    assert_eq!(found(r, "https://open.qobuz.com/track/123456", "track"), one("qobuz", "song_id", "123456"));
    assert_eq!(found(r, "https://play.qobuz.com/track/123456?utm_source=x", "track"), one("qobuz", "song_id", "123456"));
    assert_eq!(found(r, "https://open.qobuz.com/track/notanumber", "track"), None);
    assert_eq!(found(r, "https://open.qobuz.com/track/123456", "album"), None);
    assert_eq!(found(r, "https://open.qobuz.com/album/0060254797268", "album"), one("qobuz", "album_id", "0060254797268"));
    assert_eq!(found(r, "https://play.qobuz.com/album/a8x9y0z1b2c3d", "album"), one("qobuz", "album_id", "a8x9y0z1b2c3d"));
    assert_eq!(
        found(r, "https://www.qobuz.com/us-en/album/saltwater-sessions-velvet-choir/0012345678901", "album"),
        one("qobuz", "album_id", "0012345678901")
    );
    assert_eq!(found(r, "https://open.qobuz.com/artist/98765", "artist"), one("qobuz", "artist_id", "98765"));
    assert_eq!(found(r, "https://play.qobuz.com/artist/98765", "artist"), one("qobuz", "artist_id", "98765"));
    assert_eq!(found(r, "https://open.qobuz.com/artist/abc", "artist"), None);
    // Track links also count in file comments, unlike albums/artists.
    assert!(r.match_link("https://open.qobuz.com/track/123456", "track", true).is_some());
    assert!(r.match_link("https://open.qobuz.com/album/0060254797268", "album", true).is_none());
    // Opening links from stored source data.
    assert_eq!(r.open_url("qobuz", "track", &serde_json::json!({ "song_id": 123456 })).as_deref(), Some("https://open.qobuz.com/track/123456"));
    assert_eq!(r.open_url("qobuz", "album", &serde_json::json!({ "album_id": "0060254797268" })).as_deref(), Some("https://open.qobuz.com/album/0060254797268"));
    assert_eq!(r.open_url("qobuz", "artist", &serde_json::json!({ "artist_id": 98765 })).as_deref(), Some("https://open.qobuz.com/artist/98765"));
}

#[test]
fn the_built_in_ones_read_the_links_they_always_did() {
    let r = Registry::builtin();
    let id = |link: &str| r.match_bare_id(link, "track").or_else(|| r.match_link(link, "track", false)).map(|m| (m.platform, m.fields));
    let youtube = Some(("youtube".to_string(), vec![("song_id".to_string(), "dQw4w9WgXcQ".to_string())]));
    for link in [
        "dQw4w9WgXcQ",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
        "https://music.youtube.com/watch?list=x&v=dQw4w9WgXcQ",
        "http://youtu.be/dQw4w9WgXcQ?si=abc",
        "youtube.com/shorts/dQw4w9WgXcQ",
        "https://m.youtube.com/embed/dQw4w9WgXcQ",
    ] {
        assert_eq!(id(link), youtube, "{link}");
    }
    assert_eq!(id("https://evil.example/watch?v=dQw4w9WgXcQ"), None);
    assert_eq!(id("https://www.youtube.com/watch?v=short"), None);
    assert_eq!(found(r, "https://www.youtube.com/@channel", "artist"), one("youtube", "channel", "channel"));
    assert_eq!(found(r, "https://soundcloud.com/qlvarn/sets/tape", "album"), one("soundcloud", "album_permalinks", "qlvarn/sets/tape"));
    assert_eq!(found(r, "https://m.soundcloud.com/qlvarn", "artist"), one("soundcloud", "artist_permalinks", "qlvarn"));
    assert_eq!(found(r, "https://music.163.com/#/song?id=123", "track"), one("netease", "song_id", "123"));
    assert_eq!(found(r, "https://music.163.com/#/song?id=1", "album"), None);
    assert!(r.reads_site_of("https://music.163.com/#/song?id=1") && !r.reads_site_of("https://drive.google.com/x"));
}

#[test]
fn spotify_links_keep_only_the_id() {
    let r = Registry::builtin();
    let track = one("spotify", "song_id", "7v3rmoy5jcn4h5UqwQyCM3");
    assert_eq!(found(r, "https://open.spotify.com/track/7v3rmoy5jcn4h5UqwQyCM3", "track"), track);
    assert_eq!(found(r, "https://open.spotify.com/intl-fi/track/7v3rmoy5jcn4h5UqwQyCM3?si=abc123", "track"), track);
    assert_eq!(found(r, "https://open.spotify.com/album/0kAsHnAa5NaKDJAX3jfVjn", "album"), one("spotify", "album_id", "0kAsHnAa5NaKDJAX3jfVjn"));
    assert_eq!(found(r, "https://open.spotify.com/artist/67lytN32YpUxiSeWlKfHJ3", "artist"), one("spotify", "artist_id", "67lytN32YpUxiSeWlKfHJ3"));
    assert_eq!(found(r, "https://open.spotify.com/track/tooshort", "track"), None);
    assert_eq!(found(r, "https://open.spotify.com/track/7v3rmoy5jcn4h5UqwQyCM3", "album"), None);
}

#[test]
fn kuwo_qq_and_vk_links_are_read() {
    let r = Registry::builtin();
    assert_eq!(found(r, "https://www.kuwo.cn/play_detail/12345", "track"), one("kuwo", "song_id", "12345"));
    assert_eq!(found(r, "https://kuwo.cn/album_detail/678", "album"), one("kuwo", "album_id", "678"));
    assert_eq!(found(r, "https://www.kuwo.cn/singer_detail/90", "artist"), one("kuwo", "artist_id", "90"));
    assert_eq!(found(r, "https://y.qq.com/n/ryqq/songDetail/001abcXYZ", "track"), one("qq", "song_mid", "001abcXYZ"));
    assert_eq!(found(r, "https://i.y.qq.com/v8/playsong.html?songmid=001abcXYZ", "track"), one("qq", "song_mid", "001abcXYZ"));
    assert_eq!(found(r, "https://i.y.qq.com/v8/playsong.html?songid=42", "track"), one("qq", "song_id", "42"));
    assert_eq!(found(r, "https://y.qq.com/n/ryqq/albumDetail/002def", "album"), one("qq", "album_mid", "002def"));
    assert_eq!(found(r, "https://y.qq.com/n/ryqq/singer/003ghi", "artist"), one("qq", "artist_mid", "003ghi"));
    assert_eq!(r.open_url("qq", "track", &serde_json::json!({ "song_mid": "001abcXYZ" })).as_deref(), Some("https://y.qq.com/n/ryqq/songDetail/001abcXYZ"));
    assert_eq!(r.open_url("qq", "track", &serde_json::json!({ "song_id": 42 })).as_deref(), Some("https://i.y.qq.com/v8/playsong.html?songid=42"));
    assert_eq!(found(r, "https://vk.com/audio-2001234_56789", "track"), one("vk", "song_id", "-2001234_56789"));
    assert_eq!(found(r, "https://m.vk.ru/audio123_456", "track"), one("vk", "song_id", "123_456"));
    assert_eq!(
        r.open_url("bandcamp", "track", &serde_json::json!({ "song_id": 1, "url": "https://a.bandcamp.com/track/x" })).as_deref(),
        Some("https://a.bandcamp.com/track/x")
    );
    assert_eq!(
        r.open_url("bandcamp", "artist", &serde_json::json!({ "band_id": 2, "subdomain": "a" })).as_deref(),
        Some("https://a.bandcamp.com")
    );
}
