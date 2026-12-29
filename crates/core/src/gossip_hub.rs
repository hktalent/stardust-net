//! Gossip 主题中心：按 topic 订阅 iroh-gossip，收发带签名信封的消息，并把事件转给运行时事件循环。

use crate::state::{open_envelope, seal_envelope, Shared};
use bytes::Bytes;
use iroh::EndpointId;
use iroh_gossip::{Event, Gossip, GossipSender, TopicId};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum HubEvent {
    Gossip { topic: String, from: String, body: Value },
    /// 经洋葱电路匿名投递到本节点的消息（from 不可见，统一为 anonymous）。
    AnonGossip { topic: String, body: Value },
    NeighborUp { topic: String, peer: String },
    NeighborDown { topic: String, peer: String },
}

struct TopicEntry {
    sender: GossipSender,
    subscribers: HashSet<String>,
    recv_task: tokio::task::JoinHandle<()>,
}

pub struct GossipHub {
    gossip: Gossip,
    shared: Arc<Shared>,
    evt_tx: mpsc::UnboundedSender<HubEvent>,
    topics: tokio::sync::Mutex<HashMap<String, TopicEntry>>,
}

impl GossipHub {
    pub fn new(gossip: Gossip, shared: Arc<Shared>, evt_tx: mpsc::UnboundedSender<HubEvent>) -> Arc<Self> {
        Arc::new(GossipHub { gossip, shared, evt_tx, topics: tokio::sync::Mutex::new(HashMap::new()) })
    }

    /// 订阅一个 topic（hex），并把 `plugin` 记为订阅者；重复订阅只追加订阅者。
    pub async fn join(&self, plugin: &str, topic_hex: &str) -> anyhow::Result<()> {
        let mut topics = self.topics.lock().await;
        if let Some(e) = topics.get_mut(topic_hex) {
            if !plugin.is_empty() {
                e.subscribers.insert(plugin.to_string());
            }
            return Ok(());
        }
        let Some(bytes) = Shared::topic_bytes(topic_hex) else {
            anyhow::bail!("非法 topic: {topic_hex}");
        };
        let bootstrap: Vec<EndpointId> = self.shared.known_peer_ids();
        let topic = self
            .gossip
            .subscribe(TopicId::from_bytes(bytes), bootstrap)
            .await
            .map_err(|e| anyhow::anyhow!("gossip subscribe 失败: {e}"))?;
        let (sender, mut receiver) = topic.split();
        let evt_tx = self.evt_tx.clone();
        let topic_owned = topic_hex.to_string();
        let recv_task = tokio::spawn(async move {
            use futures::StreamExt;
            loop {
                match receiver.next().await {
                    Some(Ok(Event::Received(msg))) => match open_envelope(&msg.content) {
                        Ok((from, body)) => {
                            let _ = evt_tx.send(HubEvent::Gossip { topic: topic_owned.clone(), from, body });
                        }
                        Err(e) => {
                            crate::log_line("warn", &format!("丢弃未通过验签的 gossip 消息({}): {e}", crate::util::short(&topic_owned, 12)));
                        }
                    },
                    Some(Ok(Event::NeighborUp(id))) => {
                        let _ = evt_tx.send(HubEvent::NeighborUp { topic: topic_owned.clone(), peer: id.to_string() });
                    }
                    Some(Ok(Event::NeighborDown(id))) => {
                        let _ = evt_tx.send(HubEvent::NeighborDown { topic: topic_owned.clone(), peer: id.to_string() });
                    }
                    Some(Ok(Event::Lagged)) => {
                        crate::log_line("warn", "gossip 事件积压，部分事件被丢弃");
                    }
                    Some(Err(e)) => {
                        crate::log_line("warn", &format!("gossip 接收错误: {e}"));
                        break;
                    }
                    Some(Ok(_)) => {}
                    None => break,
                }
            }
        });
        let mut subs = HashSet::new();
        if !plugin.is_empty() {
            subs.insert(plugin.to_string());
        }
        topics.insert(topic_hex.to_string(), TopicEntry { sender, subscribers: subs, recv_task });
        Ok(())
    }

    pub async fn leave(&self, plugin: &str, topic_hex: &str) {
        let mut topics = self.topics.lock().await;
        let remove = if let Some(e) = topics.get_mut(topic_hex) {
            e.subscribers.remove(plugin);
            e.subscribers.is_empty()
        } else {
            false
        };
        if remove {
            if let Some(e) = topics.remove(topic_hex) {
                e.recv_task.abort();
            }
        }
    }

    /// 让某子程序退订它订阅的全部 topic；没有任何订阅者的 topic 会被移除并停止接收。
    pub async fn leave_all(&self, plugin: &str) -> Vec<String> {
        let mut topics = self.topics.lock().await;
        let mut left = Vec::new();
        let keys: Vec<String> = topics.keys().cloned().collect();
        for t in keys {
            let remove = if let Some(e) = topics.get_mut(&t) {
                let removed = e.subscribers.remove(plugin);
                removed && e.subscribers.is_empty()
            } else {
                false
            };
            if remove {
                if let Some(e) = topics.remove(&t) {
                    e.recv_task.abort();
                }
                left.push(t);
            }
        }
        left
    }

    /// 发送一条普通消息（自动用本节点密钥签名并封装信封）。
    pub async fn send(&self, topic_hex: &str, body: &Value) -> anyhow::Result<()> {
        let sender = {
            let topics = self.topics.lock().await;
            topics.get(topic_hex).map(|e| e.sender.clone())
        };
        let sender = match sender {
            Some(s) => s,
            None => {
                self.join("", topic_hex).await?;
                let topics = self.topics.lock().await;
                topics.get(topic_hex).map(|e| e.sender.clone()).ok_or_else(|| anyhow::anyhow!("topic 未加入"))?
            }
        };
        let sealed = seal_envelope(&self.shared.identity.secret, body);
        sender
            .broadcast(Bytes::from(sealed))
            .await
            .map_err(|e| anyhow::anyhow!("gossip 广播失败: {e}"))?;
        Ok(())
    }

    pub async fn subscribers(&self, topic_hex: &str) -> Vec<String> {
        let topics = self.topics.lock().await;
        topics.get(topic_hex).map(|e| e.subscribers.iter().cloned().collect()).unwrap_or_default()
    }

    /// 让所有已订阅的 topic 尝试与新节点建邻（新节点刚被发现时调用）。
    pub async fn join_peer_everywhere(&self, peer: EndpointId) {
        let senders: Vec<GossipSender> = {
            let topics = self.topics.lock().await;
            topics.values().map(|e| e.sender.clone()).collect()
        };
        for s in senders {
            let _ = s.join_peers(vec![peer]).await;
        }
    }

    /// 若某个 topic 尚无邻居，则用当前已知节点重新 join。
    pub async fn rejoin_all(&self) {
        let ids = self.shared.known_peer_ids();
        if ids.is_empty() {
            return;
        }
        let senders: Vec<GossipSender> = {
            let topics = self.topics.lock().await;
            topics.values().map(|e| e.sender.clone()).collect()
        };
        for s in senders {
            let _ = s.join_peers(ids.clone()).await;
        }
    }

    pub async fn topic_list(&self) -> Vec<Value> {
        let topics = self.topics.lock().await;
        topics
            .iter()
            .map(|(t, e)| {
                json!({
                    "topic": t,
                    "subscribers": e.subscribers.iter().cloned().collect::<Vec<_>>(),
                })
            })
            .collect()
    }
}
