const redis = require("redis");

async function warm(caches) {
  return caches.create({
    key: "homepage",
    ttl: "86400s",
  });
}
