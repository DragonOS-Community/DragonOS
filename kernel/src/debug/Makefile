
all: 
	@echo ""

CFLAGS += -I .

KALLSYMS_ELF ?= $(kernel_root_path)/kernel
KALLSYMS_BASE ?= kallsyms
KALLSYMS_GEN ?= $(kernel_root_path)/../../build-scripts/target/release/gen_kallsyms

# 生成内核栈符号表的汇编文件
generate_kallsyms:
	@echo "Generating kallsyms..."
# 请注意，这个不能使用raw的nm来处理
	nm -n -C "$(KALLSYMS_ELF)" > "$(KALLSYMS_BASE).nm"
	"$(KALLSYMS_GEN)" $(KALLSYMS_FLAGS) < "$(KALLSYMS_BASE).nm" > "$(KALLSYMS_BASE).S"
	rm -f "$(KALLSYMS_BASE).nm"
	$(CC) -c "$(KALLSYMS_BASE).S" -o "$(KALLSYMS_BASE).o"
	@echo "Kallsyms generated."


clean:
	rm -rf gen_kallsyms
