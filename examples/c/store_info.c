#include "mikrio.h"
#include <stdio.h>
#include <string.h>

static int report_error(mikrio_v1_error_t *error) {
  mikrio_v1_error_view_t view = mikrio_v1_error_view(error);
  fprintf(stderr, "%.*s\n", (int)view.code.len, (const char *)view.code.data);
  mikrio_v1_error_release(error);
  return 1;
}

int main(int argc, char **argv) {
  if (argc != 2) {
    fprintf(stderr, "usage: store-info DIRECTORY\n");
    return 1;
  }

  mikrio_v1_open_options_t options = {0};
  options.struct_size = sizeof(options);
  options.directory.data = (const uint8_t *)argv[1];
  options.directory.len = strlen(argv[1]);

  mikrio_v1_store_t *store = NULL;
  mikrio_v1_error_t *error = NULL;

  if (mikrio_v1_store_open(&options, &store, &error) != 0) {
    return report_error(error);
  }

  mikrio_v1_info_t *info = NULL;
  int result = 0;

  if (mikrio_v1_store_info(store, &info, &error) == 0) {
    mikrio_v1_info_view_t view = mikrio_v1_info_view(info);

    printf("Region: %.*s\n", (int)view.region.len,
           (const char *)view.region.data);

    mikrio_v1_info_release(info);
  } else {
    result = report_error(error);
    error = NULL;
  }

  if (mikrio_v1_store_close(store, &error) != 0) {
    result = report_error(error);
  }

  mikrio_v1_store_release(store);
  return result;
}
