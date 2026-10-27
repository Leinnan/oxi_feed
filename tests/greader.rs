#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::similar_names,
    clippy::format_collect,
    clippy::too_many_lines,
    missing_docs
)]

mod common;

use axum::http::{Method, StatusCode};
use serde_json::Value;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const BASE: &str = "/api/greader";
const FORM: (&str, &str) = ("content-type", "application/x-www-form-urlencoded");

/// A Google Reader client session.
struct Api {
    client: common::Client,
    auth: String,
}

impl Api {
    async fn get(&mut self, uri: &str) -> common::Response {
        let auth = self.auth.clone();
        self.client
            .request(
                Method::GET,
                &format!("{BASE}{uri}"),
                &[("authorization", auth.as_str())],
                None,
            )
            .await
    }

    async fn post(&mut self, uri: &str, body: &str) -> common::Response {
        let auth = self.auth.clone();
        self.client
            .request(
                Method::POST,
                &format!("{BASE}{uri}"),
                &[("authorization", auth.as_str()), FORM],
                Some(body.to_owned()),
            )
            .await
    }

    async fn unread_total(&mut self) -> i64 {
        let counts = self
            .get("/reader/api/0/unread-count?output=json")
            .await
            .json();
        counts["max"].as_i64().unwrap()
    }
}

/// An admin with an API password, a categorized feed of three entries, and a
/// logged-in API session. Returns `(app, api, feed_id, entry_ids)`.
async fn setup() -> (common::TestApp, Api, i64, Vec<i64>) {
    let app = common::app().await;
    let mut admin = app.admin().await;
    let response = admin
        .post_form(
            "/settings/api-password",
            &[("api_password", "api-secret-1")],
        )
        .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let (feed_id, ids) = common::seed_feed(
        &app,
        "admin",
        "https://a.example/feed",
        &["One", "Two", "Three"],
    )
    .await;
    let category: i64 = sqlx::query_scalar(
        "INSERT INTO categories (user_id, name) SELECT id, 'Tech' FROM users WHERE username = 'admin' RETURNING id",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE subscriptions SET category_id = ?")
        .bind(category)
        .execute(&app.state.db)
        .await
        .unwrap();

    let mut client = app.client();
    let login = client
        .request(
            Method::POST,
            &format!("{BASE}/accounts/ClientLogin"),
            &[FORM],
            Some("Email=admin&Passwd=api-secret-1".into()),
        )
        .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.body);
    let token = login
        .body
        .lines()
        .find_map(|line| line.strip_prefix("Auth="))
        .unwrap()
        .to_owned();
    assert!(login.body.starts_with("SID="));
    let api = Api {
        client,
        auth: format!("GoogleLogin auth={token}"),
    };
    (app, api, feed_id, ids)
}

#[tokio::test]
async fn client_login_rejects_bad_credentials_and_tokens() {
    let (app, mut api, _, _) = setup().await;
    let mut anonymous = app.client();
    let bad = anonymous
        .request(
            Method::POST,
            &format!("{BASE}/accounts/ClientLogin"),
            &[FORM],
            Some("Email=admin&Passwd=admin-password".into()),
        )
        .await;
    assert_eq!(
        bad.status,
        StatusCode::UNAUTHORIZED,
        "the web password must not work"
    );
    assert!(bad.body.contains("BadAuthentication"));

    let unauthenticated = anonymous
        .get(&format!(
            "{BASE}/reader/api/0/subscription/list?output=json"
        ))
        .await;
    assert_eq!(unauthenticated.status, StatusCode::UNAUTHORIZED);
    api.auth = "GoogleLogin auth=1/forged".into();
    assert_eq!(
        api.get("/reader/api/0/user-info").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn sync_session_reads_subscriptions_tags_counts_and_streams() {
    let (_app, mut api, feed_id, ids) = setup().await;

    let info = api.get("/reader/api/0/user-info").await.json();
    assert_eq!(info["userName"], "admin");

    let token = api.get("/reader/api/0/token").await;
    assert_eq!(token.status, StatusCode::OK);
    assert!(token.body.trim().len() > 20);

    let subscriptions = api
        .get("/reader/api/0/subscription/list?output=json")
        .await
        .json();
    let first = &subscriptions["subscriptions"][0];
    assert_eq!(first["id"], format!("feed/{feed_id}"));
    assert_eq!(first["url"], "https://a.example/feed");
    assert_eq!(first["categories"][0]["id"], "user/-/label/Tech");

    let tags = api.get("/reader/api/0/tag/list?output=json").await.json();
    let tag_ids: Vec<&str> = tags["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tag| tag["id"].as_str().unwrap())
        .collect();
    assert!(tag_ids.contains(&"user/-/state/com.google/starred"));
    assert!(tag_ids.contains(&"user/-/label/Tech"));

    let counts = api
        .get("/reader/api/0/unread-count?output=json")
        .await
        .json();
    assert_eq!(counts["max"], 3);
    let ids_with_counts: Vec<&str> = counts["unreadcounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|count| count["id"].as_str().unwrap())
        .collect();
    assert!(ids_with_counts.contains(&"user/-/label/Tech"));
    assert!(ids_with_counts.contains(&"user/-/state/com.google/reading-list"));

    // Paged contents with a continuation token (URL-encoded stream id).
    let page = api
        .get("/reader/api/0/stream/contents/user%2F-%2Fstate%2Fcom.google%2Freading-list?n=2&output=json")
        .await
        .json();
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["title"], "One");
    assert_eq!(
        items[0]["id"],
        format!("tag:google.com,2005:reader/item/{:016x}", ids[0])
    );
    assert_eq!(items[0]["origin"]["streamId"], format!("feed/{feed_id}"));
    assert!(
        items[0]["summary"]["content"]
            .as_str()
            .unwrap()
            .contains("Body of One")
    );
    let continuation = page["continuation"].as_str().unwrap().to_owned();
    let rest = api
        .get(&format!(
            "/reader/api/0/stream/contents/user/-/state/com.google/reading-list?n=2&c={continuation}"
        ))
        .await
        .json();
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert!(rest.get("continuation").is_none());

    // Label and feed streams, oldest first.
    let label = api
        .get("/reader/api/0/stream/contents/user/-/label/Tech?r=o")
        .await
        .json();
    assert_eq!(label["items"][0]["title"], "Three");
    let by_feed = api
        .get(&format!("/reader/api/0/stream/contents?s=feed/{feed_id}"))
        .await
        .json();
    assert_eq!(by_feed["items"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn item_ids_contents_and_tag_edits() {
    let (_app, mut api, _, ids) = setup().await;

    let refs = api
        .get("/reader/api/0/stream/items/ids?s=user/-/state/com.google/reading-list&xt=user/-/state/com.google/read&n=100")
        .await
        .json();
    let unread: Vec<i64> = refs["itemRefs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(unread, ids);

    // Mixed id forms in one call.
    let body = format!(
        "i={}&i=tag%3Agoogle.com%2C2005%3Areader%2Fitem%2F{:016x}",
        ids[0], ids[1]
    );
    let contents = api
        .post("/reader/api/0/stream/items/contents", &body)
        .await
        .json();
    let titles: Vec<&str> = contents["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["One", "Two"]);

    // Read and star with the write token.
    let token = api.get("/reader/api/0/token").await.body.trim().to_owned();
    let response = api
        .post(
            "/reader/api/0/edit-tag",
            &format!("i={}&a=user/-/state/com.google/read&T={token}", ids[0]),
        )
        .await;
    assert_eq!(response.body, "OK");
    assert_eq!(api.unread_total().await, 2);
    api.post(
        "/reader/api/0/edit-tag",
        &format!("i={}&a=user/-/state/com.google/starred", ids[1]),
    )
    .await;
    let starred = api
        .get("/reader/api/0/stream/contents/user/-/state/com.google/starred")
        .await
        .json();
    assert_eq!(starred["items"][0]["title"], "Two");
    assert!(
        starred["items"][0]["categories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "user/-/state/com.google/starred")
    );

    // Unread again, and read items are reported as such.
    api.post(
        "/reader/api/0/edit-tag",
        &format!("i={}&r=user/-/state/com.google/read", ids[0]),
    )
    .await;
    assert_eq!(api.unread_total().await, 3);

    // A wrong write token is refused.
    let refused = api
        .post(
            "/reader/api/0/edit-tag",
            &format!("i={}&a=user/-/state/com.google/read&T=wrong", ids[0]),
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mark_all_as_read_respects_the_timestamp() {
    let (app, mut api, feed_id, ids) = setup().await;
    sqlx::query("UPDATE entries SET fetched_at = unixepoch() + 1000 WHERE id = ?")
        .bind(ids[2])
        .execute(&app.state.db)
        .await
        .unwrap();
    let now_usec = time::OffsetDateTime::now_utc().unix_timestamp() * 1_000_000;
    let response = api
        .post(
            "/reader/api/0/mark-all-as-read",
            &format!("s=feed%2F{feed_id}&ts={now_usec}"),
        )
        .await;
    assert_eq!(response.body, "OK");
    assert_eq!(api.unread_total().await, 1, "the later entry stays unread");
    api.post("/reader/api/0/mark-all-as-read", "s=user/-/label/Tech")
        .await;
    assert_eq!(api.unread_total().await, 0);
}

#[tokio::test]
async fn labels_and_subscriptions_can_be_edited() {
    let (_app, mut api, feed_id, _) = setup().await;
    let response = api
        .post(
            "/reader/api/0/rename-tag",
            "s=user/-/label/Tech&dest=user/-/label/Science",
        )
        .await;
    assert_eq!(response.body, "OK");
    let tags = api.get("/reader/api/0/tag/list").await.body;
    assert!(tags.contains("user/-/label/Science") && !tags.contains("Tech"));

    api.post(
        "/reader/api/0/subscription/edit",
        &format!("ac=edit&s=feed/{feed_id}&t=Renamed&a=user/-/label/Reading"),
    )
    .await;
    let list = api.get("/reader/api/0/subscription/list").await.json();
    assert_eq!(list["subscriptions"][0]["title"], "Renamed");
    assert_eq!(
        list["subscriptions"][0]["categories"][0]["label"],
        "Reading"
    );

    api.post("/reader/api/0/disable-tag", "s=user/-/label/Reading")
        .await;
    let list = api.get("/reader/api/0/subscription/list").await.json();
    assert_eq!(list["subscriptions"][0]["categories"], Value::Array(vec![]));

    let response = api
        .post(
            "/reader/api/0/subscription/edit",
            &format!("ac=unsubscribe&s=feed/{feed_id}"),
        )
        .await;
    assert_eq!(response.body, "OK");
    let list = api.get("/reader/api/0/subscription/list").await.json();
    assert_eq!(list["subscriptions"], Value::Array(vec![]));
    assert_eq!(api.unread_total().await, 0);
}

#[tokio::test]
async fn quickadd_subscribes_and_the_php_alias_works() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rss"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<rss version="2.0"><channel><title>Quick</title><item><guid>q</guid><title>Q1</title></item></channel></rss>"#,
            "application/rss+xml",
        ))
        .mount(&server)
        .await;
    let (_app, mut api, _, _) = setup().await;
    let url = format!("{}/rss", server.uri());
    let body = serde_urlencoded::to_string([("quickadd", url.as_str())]).unwrap();
    let added = api
        .post("/reader/api/0/subscription/quickadd", &body)
        .await
        .json();
    assert_eq!(added["numResults"], 1);
    assert_eq!(added["streamName"], "Quick");

    let auth = api.auth.clone();
    let alias = api
        .client
        .request(
            Method::GET,
            "/api/greader.php/reader/api/0/subscription/list?output=json",
            &[("authorization", auth.as_str())],
            None,
        )
        .await;
    assert_eq!(alias.status, StatusCode::OK);
    assert!(alias.body.contains("Quick"));

    let missing = api.get("/reader/api/0/nope").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn changing_the_api_password_revokes_client_tokens() {
    let app = common::app().await;
    let mut admin = app.admin().await;
    admin
        .post_form(
            "/settings/api-password",
            &[("api_password", "api-secret-1")],
        )
        .await;
    let mut client = app.client();
    let login = client
        .request(
            Method::POST,
            &format!("{BASE}/accounts/ClientLogin?Email=admin&Passwd=api-secret-1"),
            &[],
            None,
        )
        .await;
    let token = login
        .body
        .lines()
        .find_map(|line| line.strip_prefix("Auth="))
        .unwrap()
        .to_owned();
    let auth = format!("GoogleLogin auth={token}");
    let ok = client
        .request(
            Method::GET,
            &format!("{BASE}/reader/api/0/user-info"),
            &[("authorization", auth.as_str())],
            None,
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK);

    admin.get("/settings").await;
    admin
        .post_form("/settings/api-password", &[("remove", "1")])
        .await;
    let revoked = client
        .request(
            Method::GET,
            &format!("{BASE}/reader/api/0/user-info"),
            &[("authorization", auth.as_str())],
            None,
        )
        .await;
    assert_eq!(revoked.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn user_labels_tag_items_and_form_streams() {
    let (app, mut api, _, ids) = setup().await;
    let item = format!("tag:google.com,2005:reader/item/{:016x}", ids[1]);
    let response = api
        .post(
            "/reader/api/0/edit-tag",
            &format!("i={}&a=user%2F-%2Flabel%2FLater", urlencode(&item)),
        )
        .await;
    assert_eq!(response.body, "OK");

    // tag/list lists the label as a tag next to the folder.
    let tags = api.get("/reader/api/0/tag/list?output=json").await.json();
    let entries: Vec<(String, String)> = tags["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tag| {
            (
                tag["id"].as_str().unwrap().to_owned(),
                tag["type"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert!(entries.contains(&("user/-/label/Tech".into(), "folder".into())));
    assert!(entries.contains(&("user/-/label/Later".into(), "tag".into())));

    // The label stream holds exactly the tagged item, which carries the label.
    let stream = api
        .get("/reader/api/0/stream/contents/user%2F-%2Flabel%2FLater?output=json")
        .await
        .json();
    let items = stream["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "Two");
    assert!(
        items[0]["categories"]
            .as_array()
            .unwrap()
            .contains(&Value::from("user/-/label/Later"))
    );
    // The folder stream still has every entry of the folder's feed.
    let folder = api
        .get("/reader/api/0/stream/contents/user%2F-%2Flabel%2FTech?output=json")
        .await
        .json();
    assert_eq!(folder["items"].as_array().unwrap().len(), 3);

    // Rename, then remove the label from the item.
    api.post(
        "/reader/api/0/rename-tag",
        "s=user%2F-%2Flabel%2FLater&dest=user%2F-%2Flabel%2FSomeday",
    )
    .await;
    let renamed = api
        .get("/reader/api/0/stream/contents/user%2F-%2Flabel%2FSomeday?output=json")
        .await
        .json();
    assert_eq!(renamed["items"].as_array().unwrap().len(), 1);
    api.post(
        "/reader/api/0/edit-tag",
        &format!("i={}&r=user%2F-%2Flabel%2FSomeday", urlencode(&item)),
    )
    .await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM entry_tags")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

fn urlencode(value: &str) -> String {
    serde_urlencoded::to_string([("v", value)])
        .unwrap()
        .trim_start_matches("v=")
        .to_owned()
}

#[tokio::test]
async fn item_json_shape_is_stable() {
    let (_app, mut api, feed_id, _) = setup().await;
    let body = api
        .get("/reader/api/0/stream/contents/user%2F-%2Fstate%2Fcom.google%2Freading-list?n=1")
        .await
        .json();
    let mut top: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    top.sort_unstable();
    assert_eq!(top, ["continuation", "id", "items", "updated"]);
    let item = &body["items"][0];
    let mut keys: Vec<&str> = item
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "alternate",
            "author",
            "canonical",
            "categories",
            "crawlTimeMsec",
            "id",
            "origin",
            "published",
            "summary",
            "timestampUsec",
            "title",
            "updated"
        ]
    );
    assert!(
        item["id"]
            .as_str()
            .unwrap()
            .starts_with("tag:google.com,2005:reader/item/")
    );
    assert_eq!(item["origin"]["streamId"], format!("feed/{feed_id}"));
    assert_eq!(item["summary"]["direction"], "ltr");
    assert_eq!(item["canonical"][0]["type"], "text/html");
    assert!(item["crawlTimeMsec"].is_string() && item["timestampUsec"].is_string());
    assert!(item["published"].is_i64());

    let ids = api
        .get("/reader/api/0/stream/items/ids?s=user/-/state/com.google/reading-list&n=2")
        .await
        .json();
    let reference = &ids["itemRefs"][0];
    assert!(reference["id"].is_string());
    assert_eq!(reference["directStreamIds"][0], format!("feed/{feed_id}"));
    assert!(reference["timestampUsec"].is_string());
    assert!(ids["continuation"].is_string());
}
