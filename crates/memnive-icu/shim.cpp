// Minimal owned ICU boundary: no ICU handles or global settings reach the host.
#include "unicode/bytestream.h"
#include "unicode/normalizer2.h"
#include "unicode/ubrk.h"
#include "unicode/udata.h"
#include "unicode/utext.h"
#include <cstdint>
#include <memory>

struct IteratorCache {
  UBreakIterator *japanese_words = nullptr;
  UBreakIterator *root_words = nullptr;
  UBreakIterator *sentences = nullptr;
  UBreakIterator *graphemes = nullptr;

  ~IteratorCache() {
    if (japanese_words != nullptr) ubrk_close(japanese_words);
    if (root_words != nullptr) ubrk_close(root_words);
    if (sentences != nullptr) ubrk_close(sentences);
    if (graphemes != nullptr) ubrk_close(graphemes);
  }
};

static UBreakIterator **cached_iterator(UBreakIteratorType kind,
                                        bool words_only) {
  static thread_local IteratorCache cache;
  switch (kind) {
  case UBRK_WORD:
    return words_only ? &cache.japanese_words : &cache.root_words;
  case UBRK_SENTENCE:
    return &cache.sentences;
  case UBRK_CHARACTER:
    return &cache.graphemes;
  default:
    return nullptr;
  }
}

struct DetachText {
  UBreakIterator *iterator;

  ~DetachText() {
    static const UChar empty_text[] = {0};
    UErrorCode ignored = U_ZERO_ERROR;
    ubrk_setText(iterator, empty_text, 0, &ignored);
  }
};

extern "C" int32_t memnive_icu_initialize(const void *data) {
  UErrorCode error = U_ZERO_ERROR;
  udata_setCommonData(data, &error);
  return error > 0 ? error : 0;
}
struct Boundary { int32_t start; int32_t end; };
static int32_t segments(const char *input, int32_t length, Boundary *output,
                        int32_t capacity, UBreakIteratorType kind, bool words_only = false) {
  UErrorCode error = U_ZERO_ERROR;
  UText text = UTEXT_INITIALIZER;
  utext_openUTF8(&text, input, length, &error);
  if (U_FAILURE(error)) return -error;
  std::unique_ptr<UText, decltype(&utext_close)> cleanup(&text, &utext_close);
  UBreakIterator **cached = cached_iterator(kind, words_only);
  if (cached == nullptr) return -U_ILLEGAL_ARGUMENT_ERROR;
  if (*cached == nullptr) {
    UBreakIterator *opened =
        ubrk_open(kind, words_only ? "ja" : "root", nullptr, 0, &error);
    if (U_FAILURE(error)) {
      if (opened != nullptr) ubrk_close(opened);
      return -error;
    }
    if (opened == nullptr) return -U_MEMORY_ALLOCATION_ERROR;
    *cached = opened;
  }
  DetachText detach{*cached};
  ubrk_setUText(*cached, &text, &error);
  if (U_FAILURE(error)) return -error;
  int32_t count = 0;
  int32_t start = ubrk_first(*cached);
  for (int32_t end = ubrk_next(*cached); end != UBRK_DONE;
       start = end, end = ubrk_next(*cached)) {
    if (!words_only ||
        ubrk_getRuleStatus(*cached) >= UBRK_WORD_NONE_LIMIT) {
      if (count == capacity) return -U_BUFFER_OVERFLOW_ERROR;
      output[count++] = {start, end};
    }
  }
  return count;
}
extern "C" int32_t memnive_icu_words(const char *input, int32_t length,
                                   Boundary *output, int32_t capacity) {
  return segments(input, length, output, capacity, UBRK_WORD, true);
}
extern "C" int32_t memnive_icu_sentences(const char *input, int32_t length,
                                       Boundary *output, int32_t capacity) {
  return segments(input, length, output, capacity, UBRK_SENTENCE);
}
extern "C" int32_t memnive_icu_word_bounds(const char *input, int32_t length,
                                         Boundary *output, int32_t capacity) {
  return segments(input, length, output, capacity, UBRK_WORD);
}
extern "C" int32_t memnive_icu_graphemes(const char *input, int32_t length,
                                       Boundary *output, int32_t capacity) {
  return segments(input, length, output, capacity, UBRK_CHARACTER);
}
// Writes the NFKC_Casefold form of the UTF-8 input and returns its length in
// bytes. A length above `capacity` means the output did not fit: nothing
// usable was written and the caller retries with that capacity.
extern "C" int32_t memnive_icu_nfkc_casefold(const char *input, int32_t length,
                                           char *output, int32_t capacity) {
  UErrorCode error = U_ZERO_ERROR;
  const icu::Normalizer2 *normalizer =
      icu::Normalizer2::getNFKCCasefoldInstance(error);
  if (U_FAILURE(error)) return -error;
  icu::CheckedArrayByteSink sink(output, capacity);
  normalizer->normalizeUTF8(0, icu::StringPiece(input, length), sink, nullptr,
                            error);
  if (U_FAILURE(error)) return -error;
  // The sink counts every byte offered to it, including those past capacity.
  if (sink.NumberOfBytesAppended() == INT32_MAX) return -U_BUFFER_OVERFLOW_ERROR;
  return sink.NumberOfBytesAppended();
}
