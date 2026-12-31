//! What happens when each kind of packet arrives, and the requests behind the
//! buttons in the interface.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::device::{Media, Message, Notice, Sink, Thread, Transfer, TransferStatus};
use crate::link::Link;
use crate::notify::{Context, Toast};
use crate::packet::{integer, Packet};
use crate::payload::Failure;
use crate::service::App;

/// Notification images are icons; anything larger isn't worth fetching.
const MAX_NOTICE_IMAGE: i64 = 1024 * 1024;
const MAX_ALBUM_ART: i64 = 8 * 1024 * 1024;

impl App {
    pub fn on_ping(&self, link: &Arc<Link>, packet: &Packet) {
        let message = packet.text("message").unwrap_or("Ping!");
        self.notifier.post(Toast::new(format!("ping-{}", crate::util::token(4)), format!("Ping from {}", link.name()), message, Context::Plain));
    }

    pub fn on_battery(&self, link: &Arc<Link>, packet: &Packet) {
        let charge = packet.int("currentCharge", -1);
        if (0..=100).contains(&charge) {
            let mut state = self.state.lock();
            let device = state.device(link.id());
            device.battery = Some(charge);
            device.charging = packet.is("isCharging");
            drop(state);
            self.touch();
        }
    }

    pub fn on_signal(&self, link: &Arc<Link>, packet: &Packet) {
        let Some(reports) = packet.body.get("signalStrengths").and_then(Value::as_object) else { return };
        let sims = reports.iter().filter_map(|(id, report)| {
            let network = report["networkType"].as_str().filter(|n| !n.is_empty() && *n != "Unknown").unwrap_or("Cellular");
            Some((id.parse::<i64>().ok()?, (network.to_string(), integer(&report["signalStrength"]).unwrap_or(0))))
        });
        self.state.lock().device(link.id()).sims = sims.collect();
        self.touch();
    }

    // MARK: Notifications

    pub fn on_notification(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        let device = link.id().to_string();
        let Some(id) = packet.text("id").map(str::to_owned) else { return };
        if !self.state.lock().wants_notifications(&device) {
            return;
        }
        if packet.is("isCancel") {
            self.remove_notice(&device, &id);
            return;
        }
        let title = packet.str("title").unwrap_or_default().to_string();
        let text = packet.str("text").or(packet.str("ticker")).unwrap_or_default().to_string();
        let time = packet.int("time", 0).max(packet.str("time").and_then(|t| t.parse().ok()).unwrap_or(0));
        let notice = Notice {
            app: packet.text("appName").unwrap_or("Notification").into(),
            date: if time > 0 { time as f64 / 1000.0 } else { crate::util::now() },
            reply_id: packet.text("requestReplyId").map(str::to_owned),
            dismissable: packet.bool("isClearable", true),
            code: crate::codes::find(&format!("{title}\n{text}")),
            image: None,
            id: id.clone(),
            title,
            text,
        };
        {
            let mut state = self.state.lock();
            let list = &mut state.device(&device).notices;
            list.retain(|n| n.id != id);
            let position = list.partition_point(|n| n.date > notice.date);
            list.insert(position, notice.clone());
        }
        self.touch();

        let silent = packet.is("silent");
        if let Some(code) = notice.code.as_deref().filter(|_| !silent && self.prefs.bool("copyCodes", false)) {
            self.clipboard.set(code);
        }
        let image = packet.payload_port().zip(packet.payload_size).filter(|(_, size)| (1..=MAX_NOTICE_IMAGE).contains(size));
        let (app, link) = (self.clone(), link.clone());
        tokio::spawn(async move {
            if let Some((port, size)) = image {
                let fetch = app.fetch(&link, port, size);
                tokio::pin!(fetch);
                // Never hold up an alert for a slow image; a late one still reaches the list.
                let quick = tokio::time::timeout(Duration::from_secs(1), &mut fetch).await;
                let late = quick.is_err();
                if late && !silent {
                    app.post_notice(&link, &notice);
                }
                let bytes = match quick {
                    Ok(bytes) => bytes,
                    Err(_) => fetch.await,
                };
                let picture = bytes.and_then(|b| crate::images::icon(&b));
                if let Some(picture) = &picture {
                    let mut state = app.state.lock();
                    if let Some(shown) = state.device(&device).notices.iter_mut().find(|n| n.id == id) {
                        shown.image = Some(picture.clone());
                    }
                }
                app.touch();
                if !late && !silent {
                    app.post_notice(&link, &Notice { image: picture, ..notice });
                }
            } else if !silent {
                app.post_notice(&link, &notice);
            }
        });
    }

    fn post_notice(&self, link: &Arc<Link>, notice: &Notice) {
        // It may have been dismissed on the phone while its image was loading.
        let current = self.state.lock().device(link.id()).notices.iter().any(|n| n.id == notice.id);
        if !current {
            return;
        }
        let mut actions = Vec::new();
        if let Some(code) = &notice.code {
            actions.push(("copy".into(), format!("Copy {code}")));
        }
        if notice.reply_id.is_some() {
            actions.push(("reply".into(), "Reply".into()));
        }
        if notice.dismissable {
            actions.push(("dismiss".into(), "Dismiss on phone".into()));
        }
        let title = if notice.title.is_empty() { notice.app.clone() } else { format!("{}: {}", notice.app, notice.title) };
        self.notifier.post(Toast {
            actions,
            // The phone's flat status-bar glyphs say nothing here, and are usually white.
            image: notice.image.clone().filter(|i| !crate::images::is_glyph(i)),
            ..Toast::new(
                notice_key(link.id(), &notice.id),
                title,
                &notice.text,
                Context::Phone { device: link.id().into(), id: notice.id.clone(), code: notice.code.clone() },
            )
        });
    }

    fn remove_notice(&self, device: &str, id: &str) {
        self.state.lock().device(device).notices.retain(|n| n.id != id);
        self.notifier.dismiss(&notice_key(device, id));
        self.touch();
    }

    pub fn dismiss_notice(&self, device: &str, id: &str) {
        if let Some(link) = self.link(device) {
            link.send(Packet::new("kdeconnect.notification.request", json!({ "cancel": id })));
        }
        self.remove_notice(device, id);
    }

    pub fn reply(&self, device: &str, id: &str, text: &str) -> bool {
        let reply_id = self.state.lock().device(device).notices.iter().find(|n| n.id == id).and_then(|n| n.reply_id.clone());
        let (Some(link), Some(reply_id)) = (self.link(device), reply_id) else { return false };
        link.send(Packet::new("kdeconnect.notification.reply", json!({ "requestReplyId": reply_id, "message": text })));
        true
    }

    // MARK: Phone media and volume

    pub fn on_phone_media(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        let id = link.id();
        if packet.has("playerList") {
            let players = packet.strings("playerList");
            let mut state = self.state.lock();
            let device = state.device(id);
            if device.media.as_ref().is_some_and(|m| !players.contains(&m.player)) {
                device.media = None;
            }
            let wanted = device.media.as_ref().map(|m| m.player.clone()).or(players.first().cloned());
            device.players = players;
            drop(state);
            if let Some(player) = wanted {
                link.send(Packet::new("kdeconnect.mpris.request", json!({ "player": player, "requestNowPlaying": true, "requestVolume": true })));
            }
            return self.touch();
        }
        if packet.is("transferringAlbumArt") {
            // Artwork isn't requested, so nothing should arrive; ignore it.
            return;
        }
        let mut state = self.state.lock();
        let media = state.device(id).media.get_or_insert_with(Media::default);
        let player = packet.str("player").unwrap_or(&media.player).to_string();
        let title = packet.str("title").unwrap_or(&media.title).to_string();
        if player != media.player || title != media.title {
            media.length = 0;
            media.set_position(0);
        }
        if packet.has("pos") || packet.has("isPlaying") {
            let position = if packet.has("pos") { packet.int("pos", 0) } else { media.position_now() };
            media.set_position(position);
        }
        media.player = player;
        media.title = title;
        if let Some(artist) = packet.str("artist") {
            media.artist = artist.into();
        }
        if let Some(album) = packet.str("album") {
            media.album = album.into();
        }
        media.length = packet.int("length", media.length);
        media.volume = packet.int("volume", media.volume);
        media.playing = packet.bool("isPlaying", media.playing);
        media.can_seek = packet.bool("canSeek", media.can_seek);
        drop(state);
        self.touch();
    }

    pub fn media_action(&self, device: &str, action: &str) {
        self.media_request(device, json!({ "action": action }));
    }

    fn media_request(&self, device: &str, mut body: Value) {
        let player = self.state.lock().device(device).media.as_ref().map(|m| m.player.clone()).filter(|p| !p.is_empty());
        if let Some(player) = player {
            body["player"] = json!(player);
        }
        if let Some(link) = self.link(device) {
            link.send(Packet::new("kdeconnect.mpris.request", body));
        }
    }

    pub fn seek_phone(&self, device: &str, position: i64) {
        let target = {
            let mut state = self.state.lock();
            let Some(media) = state.device(device).media.as_mut().filter(|m| m.can_seek && m.length > 0) else { return };
            let target = position.clamp(0, media.length);
            media.set_position(target);
            target
        };
        self.media_request(device, json!({ "SetPosition": target }));
    }

    pub fn on_sinks(&self, link: &Arc<Link>, packet: &Packet) {
        let list = packet.objects("sinkList");
        let mut state = self.state.lock();
        let sinks = &mut state.device(link.id()).sinks;
        if list.is_empty() {
            let name = packet.str("name").unwrap_or_default();
            if let Some(sink) = sinks.iter_mut().find(|s| s.name == name) {
                sink.volume = packet.int("volume", sink.volume);
            }
        } else {
            *sinks = list
                .iter()
                .map(|raw| Sink {
                    name: raw.get("name").and_then(Value::as_str).unwrap_or_default().into(),
                    volume: raw.get("volume").and_then(integer).unwrap_or(0),
                    max: raw.get("maxVolume").and_then(integer).unwrap_or(100),
                    enabled: raw.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                })
                .collect();
        }
        drop(state);
        self.touch();
    }

    /// Android takes volume changes through its media controls; desktops report sinks.
    pub fn set_phone_volume(&self, device: &str, level: f64) {
        let (has_player, sink) = {
            let mut state = self.state.lock();
            let known = state.device(device);
            let sink = known.sinks.iter().find(|s| s.enabled).or(known.sinks.first()).cloned();
            if let Some(media) = known.media.as_mut() {
                media.volume = (level * 100.0).round() as i64;
            }
            (!known.players.is_empty(), sink)
        };
        if has_player {
            self.media_request(device, json!({ "setVolume": (level * 100.0).round() as i64 }));
        } else if let (Some(link), Some(sink)) = (self.link(device), sink) {
            let volume = (level * sink.max as f64).round() as i64;
            link.send(Packet::new("kdeconnect.systemvolume.request", json!({ "name": sink.name, "volume": volume })));
        }
    }

    // MARK: Messages

    pub fn on_messages(&self, link: &Arc<Link>, packet: &Packet) {
        let messages = packet.objects("messages");
        let mut state = self.state.lock();
        let threads = &mut state.device(link.id()).threads;
        for raw in &messages {
            let message = Message::from(raw);
            threads.entry(message.thread).or_insert_with(|| Thread { id: message.thread, ..Thread::default() }).add(message);
        }
        drop(state);
        self.touch();
    }

    /// Asks for a page of messages: the newest, or those before the oldest one loaded.
    pub fn load_thread(&self, device: &str, thread: i64, earlier: bool) {
        let (before, count) = {
            let mut state = self.state.lock();
            let loaded = state.device(device).threads.get(&thread).map(|t| (t.messages.first().map(|m| m.date), t.messages.len()));
            match loaded {
                Some((Some(oldest), count)) if earlier => ((oldest * 1000.0) as i64, count.max(50)),
                _ => (-1, 50),
            }
        };
        if let Some(link) = self.link(device) {
            let body = json!({ "threadID": thread, "rangeStartTimestamp": before, "numberToRequest": count });
            link.send(Packet::new("kdeconnect.sms.request_conversation", body));
        }
    }

    pub fn send_sms(&self, device: &str, thread: Option<i64>, addresses: &[String], text: &str, sim: Option<i64>) -> bool {
        let Some(link) = self.link(device) else { return false };
        let list: Vec<Value> = addresses.iter().map(|a| json!({ "address": a })).collect();
        let mut body = json!({ "version": 2, "addresses": list, "messageBody": text });
        let mut state = self.state.lock();
        let known = state.device(device);
        // Only a SIM the phone reports now counts, and only when it has more than
        // one: the phone silently drops a message for a SIM it doesn't have.
        let used = thread.and_then(|id| known.threads.get(&id)).and_then(|t| t.messages.iter().rev().find_map(|m| m.sim));
        if let Some(sim) = sim.or(used).filter(|id| known.sims.len() > 1 && known.sims.contains_key(id)) {
            body["subID"] = json!(sim);
        }
        link.send(Packet::new("kdeconnect.sms.request", body));
        // Shown straight away; the phone's own copy is recognised as the same message.
        if let Some(open) = thread.and_then(|id| known.threads.get_mut(&id)) {
            open.add(Message {
                body: text.into(),
                addresses: addresses.to_vec(),
                date: crate::util::now(),
                kind: 2,
                thread: open.id,
                read: true,
                sim: None,
                attachments: 0,
            });
        }
        drop(state);
        self.touch();
        true
    }

    // MARK: Contacts

    fn contacts_folder(device: &str) -> PathBuf {
        crate::paths::data().join("contacts").join(device)
    }

    /// A contact's ID comes from the phone, so it's encoded before naming a file.
    fn contact_file(device: &str, uid: &str) -> PathBuf {
        Self::contacts_folder(device).join(format!("{}.vcf", &crate::util::sha256_hex(uid.as_bytes())[..32]))
    }

    fn contact_index(device: &str) -> serde_json::Map<String, Value> {
        let bytes = std::fs::read(Self::contacts_folder(device).join("index.json")).unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn load_contacts(&self, device: &str) {
        if std::mem::replace(&mut self.state.lock().device(device).contacts_loaded, true) {
            return;
        }
        let mut book = crate::contacts::ContactBook::default();
        for uid in Self::contact_index(device).keys() {
            if let Ok(text) = std::fs::read_to_string(Self::contact_file(device, uid)) {
                book.set(uid, Some(crate::contacts::parse(&text).contact).filter(|c| !c.name.is_empty()));
            }
        }
        self.state.lock().device(device).contacts = book;
    }

    /// Fetches only the contacts that are new or changed since the last sync.
    pub fn on_contact_index(&self, link: &Arc<Link>, packet: &Packet) {
        let device = link.id();
        let uids = packet.strings("uids");
        let mut index = Self::contact_index(device);
        let changed: Vec<&String> = uids
            .iter()
            .filter(|uid| index.get(*uid) != packet.body.get(*uid) || !Self::contact_file(device, uid).exists())
            .collect();
        let current: std::collections::HashSet<&String> = uids.iter().collect();
        let removed: Vec<String> = index.keys().filter(|uid| !current.contains(uid)).cloned().collect();
        for uid in &removed {
            index.remove(uid);
            let _ = std::fs::remove_file(Self::contact_file(device, uid));
            self.state.lock().device(device).contacts.set(uid, None);
        }
        for uid in &changed {
            index.insert((*uid).clone(), packet.body.get(*uid).cloned().unwrap_or(json!(0)));
        }
        let _ = crate::paths::private_dir(&Self::contacts_folder(device));
        let _ = crate::paths::write_private(&Self::contacts_folder(device).join("index.json"), &serde_json::to_vec(&index).unwrap_or_default());
        crate::log!("[Contacts] {} on the phone, {} to fetch, {} removed", uids.len(), changed.len(), removed.len());
        if !changed.is_empty() {
            link.send(Packet::new("kdeconnect.contacts.request_vcards_by_uid", json!({ "uids": changed })));
        }
        self.touch();
    }

    pub fn on_contact_cards(&self, link: &Arc<Link>, packet: &Packet) {
        let device = link.id();
        for uid in packet.strings("uids") {
            let Some(text) = packet.str(&uid) else { continue };
            let _ = crate::paths::write_private(&Self::contact_file(device, &uid), text.as_bytes());
            let contact = Some(crate::contacts::parse(text).contact).filter(|c| !c.name.is_empty());
            self.state.lock().device(device).contacts.set(&uid, contact);
        }
        self.touch();
    }

    // MARK: Sharing

    pub fn receive_folder(&self, device: &str) -> PathBuf {
        self.prefs.string(&format!("receiveFolder.{device}")).map(PathBuf::from).unwrap_or_else(crate::paths::downloads)
    }

    pub fn on_share(self: &Arc<Self>, link: &Arc<Link>, packet: &Packet) {
        if let Some(text) = packet.text("text") {
            self.clipboard.set(text);
            let toast = Toast::new(format!("text-{}", crate::util::token(4)), format!("Text from {}", link.name()), format!("Copied to the clipboard: {}", shorten(text, 200)), Context::Plain);
            return self.notifier.post(toast);
        }
        if let Some(url) = packet.text("url") {
            // Links open in the browser as KDE Connect does; other schemes could
            // start local programs, so those are only shown.
            let web = url.to_lowercase();
            if web.starts_with("https://") || web.starts_with("http://") {
                crate::util::launch("xdg-open", &[url]);
            } else {
                self.clipboard.set(url);
            }
            let body = shorten(url, 200);
            return self.notifier.post(Toast::new(format!("link-{}", crate::util::token(4)), format!("Link from {}", link.name()), body, Context::Plain));
        }
        let Some(name) = packet.str("filename") else { return };
        let name = crate::util::safe_filename(name, "Received file");
        let size = packet.payload_size.unwrap_or(0);
        let transfer = self.add_transfer(link, &name, size, true, None);
        let (app, link, port) = (self.clone(), link.clone(), packet.payload_port());
        let modified = packet.int("lastModified", 0);
        let open = packet.is("open");
        tokio::spawn(async move {
            let result = app.save_share(&link, &transfer, &name, port, size, modified).await;
            match result {
                Ok(path) => {
                    app.finish_transfer(&transfer, TransferStatus::Done, Some(path.clone()));
                    let shown = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    app.notifier.post(Toast {
                        actions: vec![("open".into(), "Open".into()), ("reveal".into(), "Show in Files".into())],
                        ..Toast::new(format!("file-{transfer}"), format!("Received from {}", link.name()), shown, Context::File(path.clone()))
                    });
                    if open {
                        open_path(&path);
                    }
                }
                Err(error) => {
                    crate::log!("[Share] {name}: {error}");
                    app.finish_transfer(&transfer, TransferStatus::Failed(error.to_string()), None);
                }
            }
        });
    }

    async fn save_share(self: &Arc<Self>, link: &Arc<Link>, transfer: &str, name: &str, port: Option<u16>, size: i64, modified: i64) -> Result<PathBuf, Failure> {
        let explain = |error: std::io::Error| Failure::Other(format!("Couldn’t save the file: {error}."));
        let folder = self.receive_folder(link.id());
        // An empty file comes without a payload.
        let downloaded = match port.filter(|_| size > 0) {
            Some(port) => {
                let mut last = 0;
                let progress = |moved: i64| {
                    // A few updates a second are plenty.
                    if moved * 100 / size > last {
                        last = moved * 100 / size;
                        self.move_transfer(transfer, moved);
                    }
                };
                Some(crate::payload::receive(&self.tls, &link.host, port, size, &link.fingerprint, progress).await?)
            }
            None if size == 0 => None,
            None => return Err(Failure::Other("The device didn’t say where to fetch the file.".into())),
        };
        let destination = crate::util::claim_unique(&folder, name).map_err(explain)?;
        if let Some(downloaded) = downloaded {
            let target = destination.clone();
            let moved = tokio::task::spawn_blocking(move || crate::util::move_file(&downloaded, &target)).await;
            if let Err(error) = moved.map_err(std::io::Error::other).and_then(|r| r) {
                let _ = std::fs::remove_file(&destination);
                return Err(explain(error));
            }
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o644));
        }
        if modified > 0 {
            let time = std::time::UNIX_EPOCH + Duration::from_millis(modified as u64);
            let _ = std::fs::File::options().write(true).open(&destination).and_then(|f| f.set_modified(time));
        }
        Ok(destination)
    }

    /// Sends files one after another, announced as a single batch.
    pub fn send_files(self: &Arc<Self>, device: &str, paths: Vec<PathBuf>) -> bool {
        let Some(link) = self.link(device) else { return false };
        let files: Vec<(PathBuf, std::fs::Metadata)> = paths
            .into_iter()
            .filter_map(|path| std::fs::metadata(&path).ok().filter(|m| m.is_file()).map(|m| (path, m)))
            .collect();
        if files.is_empty() {
            return false;
        }
        let total: u64 = files.iter().map(|f| f.1.len()).sum();
        let count = files.len();
        let queued: Vec<_> = files
            .into_iter()
            .map(|(path, meta)| {
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                (self.add_transfer(&link, &name, meta.len() as i64, false, Some(path.clone())), name, path, meta)
            })
            .collect();
        let (app, device) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            for (transfer, name, path, meta) in queued {
                let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
                let body = json!({
                    "filename": name, "lastModified": modified, "creationTime": modified,
                    "open": false, "numberOfFiles": count, "totalPayloadSize": total,
                });
                let mut result = Err(Failure::NotPickedUp);
                // Announced again if nobody came: a phone that switches networks
                // mid-send loses what was announced on its old connection.
                for _ in 0..2 {
                    result = app.offer(&device, &transfer, &path, meta.len() as i64, &body).await;
                    if !matches!(result, Err(Failure::NotPickedUp)) {
                        break;
                    }
                }
                let status = match result {
                    Ok(()) => TransferStatus::Done,
                    Err(error) => {
                        crate::log!("[Share] {name}: {error}");
                        TransferStatus::Failed(error.to_string())
                    }
                };
                app.finish_transfer(&transfer, status, None);
            }
        });
        true
    }

    async fn offer(&self, device: &str, transfer: &str, path: &Path, size: i64, body: &Value) -> Result<(), Failure> {
        let link = self.link(device).ok_or_else(|| Failure::Other("The device disconnected.".into()))?;
        let (listener, port) = crate::payload::listen().await?;
        link.send(Packet::new("kdeconnect.share.request", body.clone()).with_payload(port, size));
        if size == 0 {
            // Nothing follows, but the phone may still connect to find that out.
            let _ = tokio::time::timeout(Duration::from_secs(3), crate::payload::send(&self.tls, listener, &link.fingerprint, path, 0, |_| {})).await;
            return Ok(());
        }
        let mut last = 0;
        crate::payload::send(&self.tls, listener, &link.fingerprint, path, size, |moved| {
            if moved * 100 / size > last {
                last = moved * 100 / size;
                self.move_transfer(transfer, moved);
            }
        })
        .await
    }

    fn add_transfer(&self, link: &Arc<Link>, name: &str, total: i64, incoming: bool, path: Option<PathBuf>) -> String {
        let id = crate::util::token(8);
        let transfer = Transfer { id: id.clone(), device: link.id().into(), name: name.into(), total, moved: 0, incoming, status: TransferStatus::Active, path };
        let mut state = self.state.lock();
        state.transfers.insert(0, transfer);
        if state.transfers.len() > 200 {
            // Only finished ones make room.
            if let Some(old) = state.transfers.iter().rposition(|t| t.status != TransferStatus::Active) {
                state.transfers.remove(old);
            }
        }
        drop(state);
        self.touch();
        id
    }

    fn move_transfer(&self, id: &str, moved: i64) {
        if let Some(transfer) = self.state.lock().transfers.iter_mut().find(|t| t.id == id) {
            transfer.moved = moved;
        }
        self.touch();
    }

    fn finish_transfer(&self, id: &str, status: TransferStatus, path: Option<PathBuf>) {
        if let Some(transfer) = self.state.lock().transfers.iter_mut().find(|t| t.id == id) {
            transfer.status = status;
            transfer.path = path.or(transfer.path.take());
        }
        self.touch();
    }

    /// Fetches a small payload into memory.
    pub async fn fetch(&self, link: &Arc<Link>, port: u16, size: i64) -> Option<Vec<u8>> {
        if !(1..=MAX_ALBUM_ART).contains(&size) {
            return None;
        }
        let file = crate::payload::receive(&self.tls, &link.host, port, size, &link.fingerprint, |_| {}).await.ok()?;
        let bytes = tokio::fs::read(&file).await.ok();
        let _ = tokio::fs::remove_file(&file).await;
        bytes
    }

    // MARK: Simple requests

    pub fn request(&self, device: &str, kind: &str, body: Value) -> bool {
        let link = self.link(device);
        if let Some(link) = &link {
            link.send(Packet::new(kind, body));
        }
        link.is_some()
    }

    /// Moves the phone's pointer or types on it.
    pub fn remote_input(&self, device: &str, mut body: Value) -> bool {
        // Android skips ordinary text when there's no specialKey.
        if body.get("key").is_some() && body.get("specialKey").is_none() {
            body["specialKey"] = json!(0);
        }
        self.request(device, "kdeconnect.mousepad.request", body)
    }

    // MARK: Leaving with the phone

    /// Locks the screen when the phone has been gone for half a minute.
    pub fn away_lock(self: &Arc<Self>, device: &str, name: &str) {
        if !self.prefs.bool("awayLock", false) {
            return;
        }
        let networks = local_networks();
        let (app, device, name) = (self.clone(), device.to_string(), name.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if app.is_connected(&device) || !app.prefs.bool("awayLock", false) {
                return;
            }
            // When this computer changed networks, the phone didn't go anywhere.
            if networks != local_networks() {
                return crate::log!("[Away] {name} disconnected while the network changed; not locking");
            }
            crate::log!("[Away] {name} left; locking the screen");
            lock_screen().await;
        });
    }
}

fn local_networks() -> Vec<std::net::IpAddr> {
    let mut list: Vec<_> = if_addrs::get_if_addrs().unwrap_or_default().into_iter().map(|i| i.ip()).filter(|ip| ip.is_ipv4()).collect();
    list.sort();
    list
}

/// Locks this user's graphical sessions.
pub async fn lock_screen() {
    if crate::util::output("loginctl", &["lock-session"], 5).await.is_none() {
        let arguments = ["--user", "call", "org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver", "Lock"];
        if crate::util::output("busctl", &arguments, 5).await.is_none() {
            crate::log!("[Away] This desktop offers no way to lock the screen");
        }
    }
}

pub fn notice_key(device: &str, id: &str) -> String {
    format!("notice-{device}-{id}")
}

pub fn shorten(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}

pub fn open_path(path: &Path) {
    crate::util::launch("xdg-open", &[&path.to_string_lossy()]);
}

/// Opens the file manager with this file selected.
pub fn reveal(path: &Path) {
    let path = path.to_path_buf();
    tokio::spawn(async move {
        let uri = file_uri(&path);
        let shown = async {
            let bus = zbus::Connection::session().await?;
            let call = (vec![uri.as_str()], "");
            bus.call_method(Some("org.freedesktop.FileManager1"), "/org/freedesktop/FileManager1", Some("org.freedesktop.FileManager1"), "ShowItems", &call).await
        };
        if shown.await.is_err() {
            open_path(path.parent().unwrap_or(&path));
        }
    });
}

fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => uri.push(*byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_links_are_escaped() {
        assert_eq!(file_uri(Path::new("/home/a/Ünï 1.jpg")), "file:///home/a/%C3%9Cn%C3%AF%201.jpg");
        assert_eq!(shorten("আমি ভালো", 3), "আমি…");
    }
}
