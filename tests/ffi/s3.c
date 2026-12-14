#define _DEFAULT_SOURCE 1
#include "mikrio.h"
#include "platform.h"
#include <assert.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef NDEBUG
#error "FFI fixtures require assertions, including calls with side effects"
#endif

static mikrio_v1_span_t text(const char *value) {
  return (mikrio_v1_span_t){(const uint8_t *)value, strlen(value)};
}

static int equals(mikrio_v1_span_t value, const char *expected) {
  return value.len == strlen(expected) &&
         (value.len == 0 || memcmp(value.data, expected, value.len) == 0);
}

static void succeeded(uint32_t status, mikrio_v1_error_t **error) {
  if (status != 0) {
    mikrio_v1_error_view_t view = mikrio_v1_error_view(*error);

    fprintf(stderr, "%.*s: %.*s\n", (int)view.code.len, view.code.data,
            (int)view.message.len, view.message.data);

    mikrio_v1_error_release(*error);
    abort();
  }

  assert(*error == NULL);
}

static void delivery(mikrio_v1_s3_store_t *store, mikrio_v1_span_t bucket) {
  mikrio_v1_error_t *error = NULL;
  mikrio_v1_delivery_worker_t *worker = NULL;

  succeeded(mikrio_v1_s3_store_start_delivery(store, &worker, &error), &error);
  succeeded(mikrio_v1_delivery_worker_close(worker, &error), &error);
  mikrio_v1_delivery_worker_release(worker);

  mikrio_v1_put_input_t object = {0};
  object.struct_size = sizeof(object);
  object.bucket = bucket;
  object.key = text("originals/42");
  object.content_length = (mikrio_v1_optional_u64_t){1, 0, 4};

  mikrio_v1_enqueue_object_input_t input = {sizeof(input), text("photo-42"),
                                            &object};

  mikrio_v1_enqueue_writer_t *writer = NULL;
  mikrio_v1_delivery_t *receipt = NULL;

  succeeded(
      mikrio_v1_s3_store_begin_enqueue_object(store, &input, &writer, &error),
      &error);

  succeeded(mikrio_v1_enqueue_writer_write(writer, text("data"), &error),
            &error);

  succeeded(mikrio_v1_enqueue_writer_finish(writer, &receipt, &error), &error);
  mikrio_v1_enqueue_writer_release(writer);

  mikrio_v1_delivery_view_t view = mikrio_v1_delivery_view(receipt);
  assert(equals(view.state, "Pending"));
  assert(view.sha256.len == 64 && view.content_length == 4);

  mikrio_v1_list_deliveries_input_t list = {0};
  list.struct_size = offsetof(mikrio_v1_list_deliveries_input_t, key);
  list.key = text("ignored");
  mikrio_v1_list_deliveries_output_t *page = NULL;

  succeeded(mikrio_v1_s3_store_list_deliveries(store, &list, &page, &error),
            &error);

  assert(mikrio_v1_list_deliveries_output_view(page).item_count == 1);

  assert(equals(mikrio_v1_list_deliveries_output_item(page, 0).delivery_id,
                "photo-42"));

  assert(mikrio_v1_list_deliveries_output_item(page, 1).delivery_id.len == 0);
  mikrio_v1_list_deliveries_output_release(page);

  mikrio_v1_flush_deliveries_input_t flush = {sizeof(flush), 1};
  mikrio_v1_delivery_summary_t *summary = NULL;

  succeeded(
      mikrio_v1_s3_store_flush_deliveries(store, &flush, &summary, &error),
      &error);

  assert(mikrio_v1_delivery_summary_view(summary).timed_out == 1);
  mikrio_v1_delivery_summary_release(summary);

  mikrio_v1_delivery_input_t id = {sizeof(id), view.delivery_id};
  mikrio_v1_body_t *body = NULL;

  succeeded(mikrio_v1_s3_store_get_delivery_body(store, &id, &body, &error),
            &error);

  uint8_t bytes[4];
  uint64_t count = 0;
  succeeded(mikrio_v1_body_read_chunk(body, bytes, 4, &count, &error), &error);
  assert(count == 4 && memcmp(bytes, "data", 4) == 0);
  succeeded(mikrio_v1_body_close(body, &error), &error);
  mikrio_v1_body_release(body);

  mikrio_v1_discard_delivery_input_t discard = {sizeof(discard),
                                                view.delivery_id, view.sha256};

  mikrio_v1_delivery_t *result = NULL;

  succeeded(
      mikrio_v1_s3_store_discard_delivery(store, &discard, &result, &error),
      &error);

  mikrio_v1_delivery_release(receipt);
  assert(equals(mikrio_v1_delivery_view(result).state, "Discarded"));
  mikrio_v1_delivery_release(result);
}

static void write_back(mikrio_v1_s3_open_options_t options, const char *path) {
  char directory[1024];
  int length = snprintf(directory, sizeof(directory), "%s-outbox", path);
  assert(length > 0 && (size_t)length < sizeof(directory));

  options.struct_size = sizeof(options);
  options.directory = text(directory);
  options.write_mode = MIKRIO_V1_WRITE_BACK;

  mikrio_v1_s3_store_t *store = NULL;
  mikrio_v1_error_t *error = NULL;
  succeeded(mikrio_v1_s3_store_open(&options, &store, &error), &error);

  mikrio_v1_put_input_t input = {0};
  input.struct_size = sizeof(input);
  input.bucket = options.bucket;
  input.key = text("local/42");
  input.content_length = (mikrio_v1_optional_u64_t){1, 0, 4};
  mikrio_v1_writer_t *writer = NULL;
  mikrio_v1_put_output_t *output = NULL;

  succeeded(mikrio_v1_s3_store_begin_put_object(store, &input, &writer, &error),
            &error);

  succeeded(mikrio_v1_writer_write(writer, text("data"), &error), &error);
  succeeded(mikrio_v1_writer_finish(writer, &output, &error), &error);
  mikrio_v1_writer_release(writer);
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  mikrio_v1_s3_store_release(store);

  assert(mikrio_v1_put_output_delivery_id(output).len > 0);
  assert(equals(mikrio_v1_put_output_delivery_state(output), "Pending"));
  mikrio_v1_put_output_release(output);
}

int main(int argc, char **argv) {
  assert(argc == 2);
  mikrio_v1_s3_open_options_t options = {0};
  options.struct_size = offsetof(mikrio_v1_s3_open_options_t, capacity_bytes);
  options.directory = text(argv[1]);
  options.bucket = text("field-photos");
  options.region = text("eu-west-1");
  options.expected_bucket_owner = text("123456789012");
  write_back(options, argv[1]);

  mikrio_v1_s3_store_t *store = NULL;
  mikrio_v1_error_t *error = NULL;
  mikrio_v1_s3_info_t *info = NULL;
  mikrio_v1_cache_stats_t *stats = NULL;

  succeeded(mikrio_v1_s3_store_open(&options, &store, &error), &error);
  succeeded(mikrio_v1_s3_store_info(store, &info, &error), &error);
  succeeded(mikrio_v1_s3_store_get_cache_stats(store, &stats, &error), &error);

  mikrio_v1_read_input_t input = {0};
  input.struct_size = sizeof(input);
  input.bucket = text("another-bucket");
  input.key = text("originals/4217.jpg");
  mikrio_v1_s3_read_output_t *output = NULL;
  mikrio_v1_body_t *body = NULL;

  assert(mikrio_v1_s3_store_get_object(store, &input, &output, &body, &error));
  assert(output == NULL && body == NULL);
  assert(equals(mikrio_v1_error_view(error).code, "AccessDenied"));
  assert(mikrio_v1_error_remote_view(error).remote_status.present == 0);
  assert(mikrio_v1_error_view(error).mutation_outcome == 0);
  mikrio_v1_error_release(error);
  error = NULL;

  mikrio_v1_cache_key_input_t key = {sizeof(key), options.bucket, input.key};
  mikrio_v1_cache_removal_t *removed = NULL;
  succeeded(mikrio_v1_s3_store_unpin_object(store, &key, &error), &error);

  succeeded(mikrio_v1_s3_store_evict_object(store, &key, &removed, &error),
            &error);

  assert(mikrio_v1_cache_removal_view(removed).entries_removed == 0);
  mikrio_v1_cache_removal_release(removed);
  removed = NULL;

  succeeded(mikrio_v1_s3_store_clear_cache(store, &removed, &error), &error);
  assert(mikrio_v1_cache_removal_view(removed).entries_skipped == 0);
  mikrio_v1_cache_removal_release(removed);

  mikrio_v1_delete_input_t deletion = {0};
  deletion.struct_size = sizeof(deletion);
  deletion.bucket = input.bucket;
  deletion.key = input.key;
  mikrio_v1_s3_delete_object_output_t *deleted = NULL;
  assert(mikrio_v1_s3_store_delete_object(store, &deletion, &deleted, &error));
  assert(deleted == NULL);
  assert(equals(mikrio_v1_error_view(error).code, "AccessDenied"));
  mikrio_v1_error_release(error);
  error = NULL;

  delivery(store, options.bucket);
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  mikrio_v1_s3_store_release(store);

  assert(equals(mikrio_v1_s3_info_view(info).bucket, "field-photos"));
  assert(mikrio_v1_s3_info_view(info).capacity_bytes == 1073741824);
  assert(mikrio_v1_s3_info_freshness(info) == MIKRIO_V1_FRESHNESS_STRICT);
  assert(!mikrio_v1_s3_info_ttl_seconds(info).present);
  assert(mikrio_v1_cache_stats_pinned_bytes(stats) == 0);
  assert(mikrio_v1_cache_stats_delivery_bytes(stats) == 0);
  assert(mikrio_v1_cache_stats_view(stats).remote_requests == 0);
  assert(mikrio_v1_s3_read_output_view(NULL).tag_count.present == 0);
  mikrio_v1_s3_info_release(info);
  mikrio_v1_cache_stats_release(stats);
  mikrio_v1_s3_read_output_release(NULL);

  /* Fields beyond struct_size take their defaults, even if set in memory. */
  options.struct_size = offsetof(mikrio_v1_s3_open_options_t, freshness);
  options.freshness = MIKRIO_V1_FRESHNESS_TTL;
  succeeded(mikrio_v1_s3_store_open(&options, &store, &error), &error);
  succeeded(mikrio_v1_s3_store_info(store, &info, &error), &error);
  assert(mikrio_v1_s3_info_freshness(info) == MIKRIO_V1_FRESHNESS_STRICT);
  mikrio_v1_s3_info_release(info);
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  mikrio_v1_s3_store_release(store);

  const uint64_t partial[] = {80, 140, 152, 164, 172};

  for (size_t i = 0; i < sizeof(partial) / sizeof(partial[0]); ++i) {
    options.struct_size = partial[i];
    assert(mikrio_v1_s3_store_open(&options, &store, &error));
    assert(store == NULL);
    assert(equals(mikrio_v1_error_view(error).code, "InvalidArgument"));
    mikrio_v1_error_release(error);
    error = NULL;
  }

  options.struct_size = sizeof(options);
  assert(mikrio_v1_s3_store_open(&options, &store, &error));
  mikrio_v1_error_release(error);
  error = NULL;
  options.ttl_seconds.present = 1;
  options.ttl_seconds.value = 30;
  info = NULL;
  succeeded(mikrio_v1_s3_store_open(&options, &store, &error), &error);
  succeeded(mikrio_v1_s3_store_info(store, &info, &error), &error);
  assert(mikrio_v1_s3_info_ttl_seconds(info).value == 30);
  assert(mikrio_v1_s3_info_freshness(info) == MIKRIO_V1_FRESHNESS_TTL);
  mikrio_v1_s3_info_release(info);
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  mikrio_v1_s3_store_release(store);

  options.freshness = 0;
  options.ttl_seconds.present = 0;
  options.ttl_seconds.value = 0;
  options.offline = 1;
  succeeded(mikrio_v1_s3_store_open(&options, &store, &error), &error);
  succeeded(mikrio_v1_s3_store_info(store, &info, &error), &error);
  assert(mikrio_v1_s3_info_offline(info) == 1);
  assert(mikrio_v1_s3_info_write_mode(info) == MIKRIO_V1_WRITE_THROUGH);
  mikrio_v1_s3_info_release(info);
  input.bucket = options.bucket;
  assert(mikrio_v1_s3_store_get_object(store, &input, &output, &body, &error));
  assert(equals(mikrio_v1_error_view(error).code, "OfflineMiss"));
  mikrio_v1_error_release(error);
  error = NULL;
  succeeded(mikrio_v1_s3_store_close(store, &error), &error);
  mikrio_v1_s3_store_release(store);

  options.offline = 0;
  options.capacity_bytes.present = 1;
  assert(mikrio_v1_s3_store_open(&options, &store, &error));
  assert(store == NULL);
  assert(equals(mikrio_v1_error_view(error).code, "InvalidArgument"));
  mikrio_v1_error_release(error);
  return 0;
}
